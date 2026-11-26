//! In-memory [`BoxPlatform`] for tests.
//!
//! Models the contract of [`super::KubePlatform`]: pods start `Pending`, a second create of a
//! name is `AlreadyExists`, deletes of missing objects succeed, `list_pods` refuses more than
//! [`MAX_LISTED_PODS`], and a one-shot error can be queued per operation.
//!
//! Scratch claims model the `Retain` class: a claim binds a volume, deleting a claim whose volume
//! still says `Retain` leaves the volume `Released`, and one patched to `Delete` goes with it.
//! A pod whose box's `ReadWriteOncePod` scratch claim another live pod holds stays `Pending`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{
    BoxId, BoxPlatform, BoxSpec, CreatedPod, MAX_LISTED_PODS, ManagedBoxName, PlatformError,
    PodInfo, PodList, PodPhase, PvcState, VolumeKind,
};

/// A platform operation an error can be queued for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    /// [`BoxPlatform::ensure_home_pvc`].
    EnsureHomePvc,
    /// [`BoxPlatform::create_pod`].
    CreatePod,
    /// [`BoxPlatform::delete_pod`].
    DeletePod,
    /// [`BoxPlatform::delete_home_pvc`].
    DeleteHomePvc,
    /// [`BoxPlatform::list_pods`].
    ListPods,
    /// [`BoxPlatform::ensure_scratch_pvc`].
    EnsureScratchPvc,
    /// [`BoxPlatform::delete_scratch_pvc`].
    DeleteScratchPvc,
    /// [`BoxPlatform::get_pvc_state`].
    GetPvcState,
}

/// Reclaim policy of a fake persistent volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reclaim {
    /// The volume outlives its claim.
    Retain,
    /// The volume is deleted with its claim.
    Delete,
}

/// A step of scratch deletion, in the order the platform took it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScratchStep {
    /// The bound volume's reclaim policy was patched to `Delete`.
    PatchedToDelete(String),
    /// The claim was deleted.
    ClaimDeleted(String),
}

#[derive(Debug)]
struct FakePv {
    reclaim: Reclaim,
    released: bool,
}

#[derive(Debug)]
struct FakePvc {
    volume: Option<String>,
    terminating: bool,
}

#[derive(Debug)]
struct FakePod {
    box_name: ManagedBoxName,
    uid: String,
    phase: PodPhase,
    box_id: BoxId,
    image: Option<String>,
}

#[derive(Debug, Default)]
struct State {
    pods: BTreeMap<String, FakePod>,
    pvcs: BTreeSet<String>,
    scratch: BTreeMap<String, FakePvc>,
    volumes: BTreeMap<String, FakePv>,
    scratch_steps: Vec<ScratchStep>,
    scratch_rwop: bool,
    next_uid: u64,
    errors: HashMap<Op, VecDeque<PlatformError>>,
    calls: Vec<Op>,
    skipped: u32,
    image: Option<String>,
}

/// An in-memory cluster of box pods and home PVCs.
#[derive(Debug, Default)]
pub struct FakePlatform {
    state: Mutex<State>,
}

impl FakePlatform {
    /// An empty cluster whose scratch claims are `ReadWriteOncePod`.
    pub fn new() -> Self {
        let platform = Self::default();
        platform.lock().scratch_rwop = true;
        platform
    }

    /// Makes later scratch claims `ReadWriteOnce`, so a second pod may share them.
    pub fn set_scratch_rwo(&self) {
        self.lock().scratch_rwop = false;
    }

    /// Marks the box's scratch claim `Terminating`. Returns false when it does not exist.
    pub fn set_scratch_terminating(&self, box_id: BoxId) -> bool {
        self.lock()
            .scratch
            .get_mut(&box_id.scratch_pvc_name())
            .map(|pvc| pvc.terminating = true)
            .is_some()
    }

    /// Reclaim policy and whether it is `Released` for the volume bound to the box's scratch
    /// claim, or left behind by it. `None` when no such volume exists.
    pub fn scratch_volume(&self, box_id: BoxId) -> Option<(Reclaim, bool)> {
        self.lock()
            .volumes
            .get(&pv_name(box_id))
            .map(|pv| (pv.reclaim, pv.released))
    }

    /// Whether the box's scratch claim exists, `Terminating` or not.
    pub fn has_scratch_pvc(&self, box_id: BoxId) -> bool {
        self.lock().scratch.contains_key(&box_id.scratch_pvc_name())
    }

    /// The scratch deletion steps taken so far, in order.
    pub fn scratch_steps(&self) -> Vec<ScratchStep> {
        self.lock().scratch_steps.clone()
    }

    /// Sets the image later [`BoxPlatform::create_pod`] calls record, as the configured image of
    /// the server that creates them. `None` makes the pod's image unknown.
    pub fn set_create_image(&self, image: Option<&str>) {
        self.lock().image = image.map(str::to_owned);
    }

    /// Replaces the image of an existing pod. Returns false when the pod does not exist.
    pub fn set_pod_image(&self, name: &str, image: Option<&str>) -> bool {
        self.lock()
            .pods
            .get_mut(name)
            .map(|pod| pod.image = image.map(str::to_owned))
            .is_some()
    }

    /// The UID of the pod, when it exists.
    pub fn pod_uid(&self, name: &str) -> Option<String> {
        self.lock().pods.get(name).map(|pod| pod.uid.clone())
    }

    /// Makes later [`BoxPlatform::list_pods`] calls report `count` unreadable labelled pods.
    pub fn set_skipped(&self, count: u32) {
        self.lock().skipped = count;
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter(&self, op: Op) -> Result<MutexGuard<'_, State>, PlatformError> {
        let mut state = self.lock();
        state.calls.push(op);
        state
            .errors
            .get_mut(&op)
            .and_then(VecDeque::pop_front)
            .map_or_else(|| Ok(state), Err)
    }

    /// Makes the next call of `op` fail with `error`. Queued errors fire in order, once each.
    pub fn inject_error(&self, op: Op, error: PlatformError) {
        self.lock().errors.entry(op).or_default().push_back(error);
    }

    /// Sets the phase of an existing pod. Returns false when the pod does not exist, or when the
    /// phase is `Running` and another live pod holds the same box's `ReadWriteOncePod`
    /// scratch claim: that pod stays `Pending`.
    pub fn set_phase(&self, name: &str, phase: PodPhase) -> bool {
        let mut state = self.lock();
        let Some(box_id) = state.pods.get(name).map(|pod| pod.box_id) else {
            return false;
        };
        let held = state.scratch_rwop
            && state.scratch.contains_key(&box_id.scratch_pvc_name())
            && state.pods.iter().any(|(other, pod)| {
                other != name
                    && pod.box_id == box_id
                    && !pod.phase.is_over()
                    && pod.phase != PodPhase::Pending
            });
        if phase == PodPhase::Running && held {
            return false;
        }
        state
            .pods
            .get_mut(name)
            .map(|pod| pod.phase = phase)
            .is_some()
    }

    /// Names of the pods that exist, sorted.
    pub fn pod_names(&self) -> Vec<String> {
        self.lock().pods.keys().cloned().collect()
    }

    /// Whether the box's home PVC exists.
    pub fn has_home_pvc(&self, box_id: BoxId) -> bool {
        self.lock().pvcs.contains(&box_id.home_pvc_name())
    }

    /// Every operation called so far, in order, including ones that failed by injection.
    pub fn calls(&self) -> Vec<Op> {
        self.lock().calls.clone()
    }
}

fn pv_name(box_id: BoxId) -> String {
    format!("pv-scratch-{}", box_id.get())
}

impl BoxPlatform for FakePlatform {
    fn ensure_home_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        let result = self.enter(Op::EnsureHomePvc).map(|mut state| {
            state.pvcs.insert(spec.box_id().home_pvc_name());
        });
        std::future::ready(result)
    }

    fn create_pod(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<CreatedPod, PlatformError>> + Send {
        let result = self.enter(Op::CreatePod).and_then(|mut state| {
            let name = spec.box_name().as_str().to_owned();
            if state.pods.contains_key(&name) {
                return Err(PlatformError::AlreadyExists);
            }
            state.next_uid += 1;
            let image = state.image.clone();
            let uid = format!("fake-uid-{}", state.next_uid);
            state.pods.insert(
                name.clone(),
                FakePod {
                    box_name: spec.box_name().clone(),
                    uid: uid.clone(),
                    phase: PodPhase::Pending,
                    box_id: spec.box_id(),
                    image,
                },
            );
            Ok(CreatedPod { name, uid })
        });
        std::future::ready(result)
    }

    fn delete_pod(
        &self,
        name: &ManagedBoxName,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        let result = self.enter(Op::DeletePod).map(|mut state| {
            state.pods.remove(name.as_str());
        });
        std::future::ready(result)
    }

    fn delete_home_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        let result = self.enter(Op::DeleteHomePvc).map(|mut state| {
            state.pvcs.remove(&box_id.home_pvc_name());
        });
        std::future::ready(result)
    }

    fn ensure_scratch_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        let result = self.enter(Op::EnsureScratchPvc).map(|mut state| {
            let box_id = spec.box_id();
            let volume = pv_name(box_id);
            state
                .scratch
                .entry(box_id.scratch_pvc_name())
                .or_insert_with(|| FakePvc {
                    volume: Some(volume.clone()),
                    terminating: false,
                });
            state.volumes.entry(volume).or_insert(FakePv {
                reclaim: Reclaim::Retain,
                released: false,
            });
        });
        std::future::ready(result)
    }

    fn delete_scratch_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        let result = self.enter(Op::DeleteScratchPvc).map(|mut state| {
            let name = box_id.scratch_pvc_name();
            let Some(pvc) = state.scratch.get(&name) else {
                return;
            };
            if pvc.terminating {
                return;
            }
            if let Some(volume) = pvc.volume.clone() {
                if let Some(pv) = state.volumes.get_mut(&volume) {
                    pv.reclaim = Reclaim::Delete;
                }
                state
                    .scratch_steps
                    .push(ScratchStep::PatchedToDelete(volume));
            }
            state
                .scratch_steps
                .push(ScratchStep::ClaimDeleted(name.clone()));
            let removed = state.scratch.remove(&name);
            if let Some(volume) = removed.and_then(|pvc| pvc.volume) {
                match state.volumes.get(&volume).map(|pv| pv.reclaim) {
                    Some(Reclaim::Delete) => {
                        state.volumes.remove(&volume);
                    }
                    Some(Reclaim::Retain) => {
                        if let Some(pv) = state.volumes.get_mut(&volume) {
                            pv.released = true;
                        }
                    }
                    None => {}
                }
            }
        });
        std::future::ready(result)
    }

    fn get_pvc_state(
        &self,
        box_id: BoxId,
        kind: VolumeKind,
    ) -> impl Future<Output = Result<PvcState, PlatformError>> + Send {
        let result = self.enter(Op::GetPvcState).map(|state| match kind {
            VolumeKind::Home => {
                if state.pvcs.contains(&box_id.home_pvc_name()) {
                    PvcState::Bound
                } else {
                    PvcState::Absent
                }
            }
            VolumeKind::Scratch => match state.scratch.get(&box_id.scratch_pvc_name()) {
                Some(pvc) if !pvc.terminating => PvcState::Bound,
                _ => PvcState::Absent,
            },
        });
        std::future::ready(result)
    }

    fn list_pods(&self) -> impl Future<Output = Result<PodList, PlatformError>> + Send {
        let result = self.enter(Op::ListPods).and_then(|state| {
            if state.pods.len() > MAX_LISTED_PODS as usize {
                return Err(PlatformError::TooManyPods);
            }
            Ok(PodList {
                pods: state
                    .pods
                    .iter()
                    .map(|(name, pod)| PodInfo {
                        name: name.clone(),
                        uid: pod.uid.clone(),
                        phase: pod.phase,
                        box_name: pod.box_name.clone(),
                        image: pod.image.clone(),
                    })
                    .collect(),
                skipped: state.skipped,
            })
        });
        std::future::ready(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, box_id: i64, owner: i64) -> BoxSpec {
        BoxSpec::new(name, box_id, owner)
            .unwrap_or_else(|err| unreachable!("fixture is valid: {err}"))
    }

    #[tokio::test]
    async fn expiry_patches_the_volume_to_delete_before_the_claim_goes() {
        let fake = FakePlatform::new();
        let a = spec("sbx-1", 7, 3);
        assert!(fake.ensure_scratch_pvc(&a).await.is_ok());
        assert_eq!(
            fake.scratch_volume(a.box_id()),
            Some((Reclaim::Retain, false))
        );
        assert!(fake.delete_scratch_pvc(a.box_id()).await.is_ok());
        assert_eq!(
            fake.scratch_steps(),
            [
                ScratchStep::PatchedToDelete("pv-scratch-7".to_owned()),
                ScratchStep::ClaimDeleted("scratch-7".to_owned()),
            ]
        );
        assert_eq!(fake.scratch_volume(a.box_id()), None);
        assert!(!fake.has_scratch_pvc(a.box_id()));
    }

    #[tokio::test]
    async fn a_terminating_claim_reads_absent() {
        let fake = FakePlatform::new();
        let a = spec("sbx-1", 7, 3);
        assert!(fake.ensure_scratch_pvc(&a).await.is_ok());
        let box_id = a.box_id();
        assert_eq!(
            fake.get_pvc_state(box_id, VolumeKind::Scratch).await,
            Ok(PvcState::Bound)
        );
        assert!(fake.set_scratch_terminating(box_id));
        assert_eq!(
            fake.get_pvc_state(box_id, VolumeKind::Scratch).await,
            Ok(PvcState::Absent)
        );
    }

    #[tokio::test]
    async fn two_boxes_of_one_owner_run_side_by_side_on_their_own_claims() {
        let fake = FakePlatform::new();
        let (first, second) = (spec("sbx-1", 1, 7), spec("sbx-2", 2, 7));
        for pod in [&first, &second] {
            assert!(fake.ensure_home_pvc(pod).await.is_ok());
            assert!(fake.ensure_scratch_pvc(pod).await.is_ok());
            assert!(fake.create_pod(pod).await.is_ok());
        }
        assert!(fake.has_scratch_pvc(first.box_id()));
        assert!(fake.has_scratch_pvc(second.box_id()));
        assert!(fake.has_home_pvc(first.box_id()));
        assert!(fake.has_home_pvc(second.box_id()));
        assert!(fake.set_phase("sbx-1", PodPhase::Running));
        assert!(fake.set_phase("sbx-2", PodPhase::Running));
    }
}
