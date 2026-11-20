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

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, owner: i64) -> BoxSpec {
        match BoxSpec::new(name, owner) {
            Ok(spec) => spec,
            Err(err) => unreachable!("fixture is valid: {err}"),
        }
    }

    #[tokio::test]
    async fn pods_start_pending_and_duplicates_are_refused() {
        let fake = FakePlatform::new();
        let created = fake.create_pod(&spec("sbx-1", 5)).await;
        assert_eq!(created.as_ref().map(|c| c.name.as_str()), Ok("sbx-1"));
        assert_eq!(
            fake.create_pod(&spec("sbx-1", 5)).await,
            Err(PlatformError::AlreadyExists)
        );
        let listed = fake.list_pods().await.unwrap_or_default();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].phase, PodPhase::Pending);
        assert_eq!(Some(listed[0].uid.clone()), created.ok().map(|c| c.uid));
    }

    #[tokio::test]
    async fn phases_change_and_uids_differ_per_create() {
        let fake = FakePlatform::new();
        let a = fake.create_pod(&spec("sbx-1", 5)).await.map(|c| c.uid);
        let b = fake.create_pod(&spec("sbx-2", 5)).await.map(|c| c.uid);
        assert_ne!(a, b);
        assert!(fake.set_phase("sbx-1", PodPhase::Running));
        assert!(fake.set_phase("sbx-2", PodPhase::Failed));
        assert!(!fake.set_phase("sbx-3", PodPhase::Failed));
        let phases: Vec<PodPhase> = fake
            .list_pods()
            .await
            .unwrap_or_default()
            .iter()
            .map(|p| p.phase)
            .collect();
        assert_eq!(phases, [PodPhase::Running, PodPhase::Failed]);
    }

    #[tokio::test]
    async fn deletes_of_missing_objects_succeed_and_recreate_gets_a_new_uid() {
        let fake = FakePlatform::new();
        let name = match ManagedBoxName::new("sbx-1") {
            Ok(n) => n,
            Err(err) => unreachable!("{err}"),
        };
        assert_eq!(fake.delete_pod(&name).await, Ok(()));
        let first = fake.create_pod(&spec("sbx-1", 5)).await.map(|c| c.uid);
        assert_eq!(fake.delete_pod(&name).await, Ok(()));
        assert_eq!(fake.pod_names().len(), 0);
        let second = fake.create_pod(&spec("sbx-1", 5)).await.map(|c| c.uid);
        assert_ne!(first, second);
        let owner = match OwnerId::new(5) {
            Ok(o) => o,
            Err(err) => unreachable!("{err}"),
        };
        assert_eq!(fake.delete_home_pvc(owner).await, Ok(()));
    }

    #[tokio::test]
    async fn home_pvc_is_idempotent_and_outlives_pods() {
        let fake = FakePlatform::new();
        let owner = match OwnerId::new(5) {
            Ok(o) => o,
            Err(err) => unreachable!("{err}"),
        };
        assert!(!fake.has_home_pvc(owner));
        assert_eq!(fake.ensure_home_pvc(&spec("sbx-1", 5)).await, Ok(()));
        assert_eq!(fake.ensure_home_pvc(&spec("sbx-2", 5)).await, Ok(()));
        assert!(fake.has_home_pvc(owner));
        assert_eq!(fake.delete_home_pvc(owner).await, Ok(()));
        assert!(!fake.has_home_pvc(owner));
    }

    #[tokio::test]
    async fn injected_errors_fire_once_in_order_and_change_nothing() {
        let fake = FakePlatform::new();
        fake.inject_error(Op::CreatePod, PlatformError::Unavailable);
        fake.inject_error(Op::CreatePod, PlatformError::Timeout);
        assert_eq!(
            fake.create_pod(&spec("sbx-1", 5)).await,
            Err(PlatformError::Unavailable)
        );
        assert_eq!(
            fake.create_pod(&spec("sbx-1", 5)).await,
            Err(PlatformError::Timeout)
        );
        assert_eq!(fake.pod_names().len(), 0);
        assert!(fake.create_pod(&spec("sbx-1", 5)).await.is_ok());
        fake.inject_error(Op::ListPods, PlatformError::Rejected);
        assert_eq!(fake.list_pods().await, Err(PlatformError::Rejected));
        assert!(fake.list_pods().await.is_ok());
        assert_eq!(
            fake.calls(),
            [
                Op::CreatePod,
                Op::CreatePod,
                Op::CreatePod,
                Op::ListPods,
                Op::ListPods
            ]
        );
    }

    #[tokio::test]
    async fn listing_more_than_the_cap_is_refused_like_the_real_platform() {
        let fake = FakePlatform::new();
        for i in 0..=MAX_LISTED_PODS {
            assert!(fake.create_pod(&spec(&format!("sbx-{i}"), 5)).await.is_ok());
        }
        assert_eq!(fake.list_pods().await, Err(PlatformError::TooManyPods));
    }
}
