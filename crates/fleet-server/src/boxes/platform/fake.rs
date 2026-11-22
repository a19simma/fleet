//! In-memory [`BoxPlatform`] for tests.
//!
//! Models the contract of [`super::KubePlatform`]: pods start `Pending`, a second create of a
//! name is `AlreadyExists`, deletes of missing objects succeed, `list_pods` refuses more than
//! [`MAX_LISTED_PODS`], and a one-shot error can be queued per operation.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{
    BoxPlatform, BoxSpec, CreatedPod, MAX_LISTED_PODS, ManagedBoxName, OwnerId, PlatformError,
    PodInfo, PodList, PodPhase,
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
}

#[derive(Debug)]
struct FakePod {
    box_name: ManagedBoxName,
    uid: String,
    phase: PodPhase,
}

#[derive(Debug, Default)]
struct State {
    pods: BTreeMap<String, FakePod>,
    pvcs: BTreeSet<String>,
    next_uid: u64,
    errors: HashMap<Op, VecDeque<PlatformError>>,
    calls: Vec<Op>,
    skipped: u32,
}

/// An in-memory cluster of box pods and home PVCs.
#[derive(Debug, Default)]
pub struct FakePlatform {
    state: Mutex<State>,
}

impl FakePlatform {
    /// An empty cluster.
    pub fn new() -> Self {
        Self::default()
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

    /// Sets the phase of an existing pod. Returns false when the pod does not exist.
    pub fn set_phase(&self, name: &str, phase: PodPhase) -> bool {
        self.lock()
            .pods
            .get_mut(name)
            .map(|pod| pod.phase = phase)
            .is_some()
    }

    /// Names of the pods that exist, sorted.
    pub fn pod_names(&self) -> Vec<String> {
        self.lock().pods.keys().cloned().collect()
    }

    /// Whether the owner's home PVC exists.
    pub fn has_home_pvc(&self, owner: OwnerId) -> bool {
        self.lock().pvcs.contains(&owner.home_pvc_name())
    }

    /// Every operation called so far, in order, including ones that failed by injection.
    pub fn calls(&self) -> Vec<Op> {
        self.lock().calls.clone()
    }
}

impl BoxPlatform for FakePlatform {
    fn ensure_home_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        let result = self.enter(Op::EnsureHomePvc).map(|mut state| {
            state.pvcs.insert(spec.owner().home_pvc_name());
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
            let uid = format!("fake-uid-{}", state.next_uid);
            state.pods.insert(
                name.clone(),
                FakePod {
                    box_name: spec.box_name().clone(),
                    uid: uid.clone(),
                    phase: PodPhase::Pending,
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
        owner: OwnerId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        let result = self.enter(Op::DeleteHomePvc).map(|mut state| {
            state.pvcs.remove(&owner.home_pvc_name());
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
                    })
                    .collect(),
                skipped: state.skipped,
            })
        });
        std::future::ready(result)
    }
}
