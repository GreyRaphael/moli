use std::{collections::HashMap, hash::Hash, net::IpAddr, sync::OnceLock, time::Instant};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender};
use curl::{
    easy::{Easy2, Handler, List},
    multi::MultiWaker,
};
use moli_dns_resolver::{DnsCachePartition, DnsLookupResult, DnsResolverService, DnsTarget};

/// Process-shared default DNS cache partition for direct, unproxied requests.
///
/// Proxied requests and explicit `CURLOPT_RESOLVE` overrides stay curl-managed
/// and never enter [`CurlDnsOwnerResidence`]. Sharing this default partition
/// lets ephemeral or isolated browser contexts reuse `DnsResolverService`'s
/// short positive cache while callers that require DNS cache isolation can
/// still opt into an explicit [`DnsCachePartition::fresh()`].
pub(crate) fn shared_dns_cache_partition() -> DnsCachePartition {
    static SHARED_PARTITION: OnceLock<DnsCachePartition> = OnceLock::new();
    *SHARED_PARTITION.get_or_init(DnsCachePartition::fresh)
}

/// Curl-side policy for DNS ownership before a transfer enters the multi set.
///
/// `origin == None` means curl owns name resolution. `Some` means the transfer
/// must first wait in [`CurlDnsOwnerResidence`]. After that residence installs
/// the exact address list with `CURLOPT_RESOLVE`, this object transitions back
/// to curl-managed so a requeued transfer cannot resolve twice.
#[derive(Debug)]
pub struct CurlDnsResolution {
    origin: Option<Box<CurlDnsOriginResolution>>,
}

#[derive(Debug)]
struct CurlDnsOriginResolution {
    target: DnsTarget,
    /// Existing caller-provided `CURLOPT_RESOLVE` entries that must remain
    /// installed when the generated origin answer is added.
    static_entries: Vec<String>,
    /// Optional explicit cache partition override for isolated requests.
    partition: Option<DnsCachePartition>,
}

impl CurlDnsResolution {
    pub fn curl_managed() -> Self {
        Self { origin: None }
    }

    pub fn resolve_origin(target: DnsTarget, static_entries: Vec<String>) -> Self {
        Self {
            origin: Some(Box::new(CurlDnsOriginResolution {
                target,
                static_entries,
                partition: None,
            })),
        }
    }

    /// Resolves `target` through an explicit isolated DNS cache partition
    /// instead of inheriting the runtime's default partition.
    pub fn resolve_origin_in_partition(
        target: DnsTarget,
        static_entries: Vec<String>,
        partition: DnsCachePartition,
    ) -> Self {
        Self {
            origin: Some(Box::new(CurlDnsOriginResolution {
                target,
                static_entries,
                partition: Some(partition),
            })),
        }
    }

    #[cfg(test)]
    pub(crate) fn target(&self) -> Option<&DnsTarget> {
        self.origin.as_ref().map(|resolution| &resolution.target)
    }

    pub(crate) fn target_and_partition(&self) -> Option<(DnsTarget, Option<DnsCachePartition>)> {
        self.origin
            .as_ref()
            .map(|resolution| (resolution.target.clone(), resolution.partition))
    }

    /// Installs a successful shared-resolver answer and consumes that policy.
    pub(crate) fn install<H: Handler>(
        &mut self,
        easy: &mut Easy2<H>,
        addresses: &[IpAddr],
    ) -> Result<()> {
        let Some(resolution) = self.origin.as_ref() else {
            return Ok(());
        };
        let mut resolve = List::new();
        for entry in &resolution.static_entries {
            resolve
                .append(entry)
                .with_context(|| anyhow!("failed to preserve curl host resolve entry `{entry}`"))?;
        }
        let addresses = addresses
            .iter()
            .map(|address| match address {
                IpAddr::V4(address) => address.to_string(),
                IpAddr::V6(address) => format!("[{address}]"),
            })
            .collect::<Vec<_>>()
            .join(",");
        let generated_entry = format!(
            "{}:{}:{addresses}",
            resolution.target.host(),
            resolution.target.port()
        );
        resolve.append(&generated_entry).with_context(|| {
            anyhow!("failed to build curl DNS resolve entry `{generated_entry}`")
        })?;
        easy.resolve(resolve)
            .context("failed to install shared DNS result on curl request")?;
        self.origin = None;
        Ok(())
    }
}

pub(crate) struct CurlDnsOwnerCompletion<I> {
    request_id: I,
    result: DnsLookupResult,
}

pub(crate) struct CurlDnsReady<P> {
    pub(crate) pending: P,
    pub(crate) result: DnsLookupResult,
}

/// Curl-owner residence for transfers parked on shared DNS resolution.
///
/// The generic pending transfer stays here while `moli-dns-resolver`
/// owns only the lookup. Completion returns through a channel and is claimed by
/// exact request identity on the curl owner; a late completion after shutdown
/// cannot recover or mutate a retired transfer.
pub(crate) struct CurlDnsOwnerResidence<I, P> {
    partition: DnsCachePartition,
    completion_tx: Sender<CurlDnsOwnerCompletion<I>>,
    completion_rx: Receiver<CurlDnsOwnerCompletion<I>>,
    waiting: HashMap<I, P>,
}

impl<I, P> Default for CurlDnsOwnerResidence<I, P> {
    fn default() -> Self {
        Self::with_partition(shared_dns_cache_partition())
    }
}

impl<I, P> CurlDnsOwnerResidence<I, P> {
    pub(crate) fn with_partition(partition: DnsCachePartition) -> Self {
        let (completion_tx, completion_rx) = crossbeam_channel::unbounded();
        Self {
            partition,
            completion_tx,
            completion_rx,
            waiting: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_isolated_partition() -> Self {
        Self::with_partition(DnsCachePartition::fresh())
    }

    #[cfg(test)]
    pub(crate) fn partition(&self) -> DnsCachePartition {
        self.partition
    }
}

impl<I, P> CurlDnsOwnerResidence<I, P>
where
    I: Copy + Eq + Hash + Send + 'static,
{
    pub(crate) fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    pub(crate) fn completion_receiver(&self) -> &Receiver<CurlDnsOwnerCompletion<I>> {
        &self.completion_rx
    }

    pub(crate) fn start(
        &mut self,
        request_id: I,
        pending: P,
        target: DnsTarget,
        partition_override: Option<DnsCachePartition>,
        owner_waker: MultiWaker,
    ) {
        self.start_with_resolver(
            request_id,
            pending,
            target,
            partition_override,
            move |partition, target, completion| match DnsResolverService::shared() {
                Ok(service) => service.resolve(partition, target, move |result| {
                    completion(result);
                    let _ = owner_waker.wakeup();
                }),
                Err(error) => {
                    completion(Err(error));
                    let _ = owner_waker.wakeup();
                }
            },
        );
    }

    fn start_with_resolver(
        &mut self,
        request_id: I,
        pending: P,
        target: DnsTarget,
        partition_override: Option<DnsCachePartition>,
        resolve: impl FnOnce(
            DnsCachePartition,
            DnsTarget,
            Box<dyn FnOnce(DnsLookupResult) + Send + 'static>,
        ),
    ) {
        let previous = self.waiting.insert(request_id, pending);
        assert!(
            previous.is_none(),
            "curl owner DNS request identity is unique"
        );

        let partition = partition_override.unwrap_or(self.partition);
        let completion_tx = self.completion_tx.clone();
        resolve(
            partition,
            target,
            Box::new(move |result| {
                let _ = completion_tx.send(CurlDnsOwnerCompletion { request_id, result });
            }),
        );
    }

    pub(crate) fn claim(
        &mut self,
        completion: CurlDnsOwnerCompletion<I>,
    ) -> Option<CurlDnsReady<P>> {
        let pending = self.waiting.remove(&completion.request_id)?;
        Some(CurlDnsReady {
            pending,
            result: completion.result,
        })
    }

    pub(crate) fn try_claim_next(&mut self) -> Option<CurlDnsReady<P>> {
        loop {
            let completion = self.completion_rx.try_recv().ok()?;
            if let Some(ready) = self.claim(completion) {
                return Some(ready);
            }
        }
    }

    pub(crate) fn next_deadline(
        &self,
        mut deadline_for: impl FnMut(&P) -> Option<Instant>,
    ) -> Option<Instant> {
        self.waiting.values().filter_map(&mut deadline_for).min()
    }

    /// Retires expired requests from the owner residence.
    ///
    /// The resolver may still publish a late completion because a blocking
    /// system lookup cannot be cancelled safely. Exact request identity makes
    /// that completion harmless: [`Self::claim`] ignores it after this method
    /// removes the waiting entry.
    pub(crate) fn take_expired(
        &mut self,
        now: Instant,
        mut deadline_for: impl FnMut(&P) -> Option<Instant>,
    ) -> Vec<P> {
        let expired_ids = self
            .waiting
            .iter()
            .filter_map(|(request_id, pending)| {
                deadline_for(pending)
                    .is_some_and(|deadline| deadline <= now)
                    .then_some(*request_id)
            })
            .collect::<Vec<_>>();
        expired_ids
            .into_iter()
            .filter_map(|request_id| self.waiting.remove(&request_id))
            .collect()
    }

    pub(crate) fn drain(&mut self) -> impl Iterator<Item = P> + '_ {
        self.waiting.drain().map(|(_, pending)| pending)
    }

    /// Removes retired work without letting a late resolver result recover it.
    pub(crate) fn take_matching(&mut self, mut predicate: impl FnMut(&P) -> bool) -> Vec<P> {
        let ids: Vec<_> = self
            .waiting
            .iter()
            .filter_map(|(id, pending)| predicate(pending).then_some(*id))
            .collect();
        ids.into_iter()
            .filter_map(|id| self.waiting.remove(&id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::{net::IpAddr, sync::Arc};

    use curl::easy::Handler;

    use super::*;

    #[derive(Debug)]
    struct TestHandler;

    impl Handler for TestHandler {}

    fn test_result() -> DnsLookupResult {
        Ok(Arc::from([IpAddr::from([127, 0, 0, 1])]))
    }

    #[test]
    fn installed_origin_transitions_back_to_curl_managed() {
        let target = DnsTarget::new("example.test", 443);
        let mut policy = CurlDnsResolution::resolve_origin(target.clone(), Vec::new());
        let mut easy = Easy2::new(TestHandler);

        assert_eq!(policy.target(), Some(&target));
        policy
            .install(&mut easy, &[IpAddr::from([127, 0, 0, 1])])
            .expect("resolved origin should install on curl");
        assert_eq!(policy.target(), None);
    }

    #[test]
    fn exact_completion_can_be_claimed_only_once() {
        let mut residence = CurlDnsOwnerResidence::<u64, _>::default();
        let request_id = 7;
        residence.waiting.insert(request_id, "pending");

        let ready = residence
            .claim(CurlDnsOwnerCompletion {
                request_id,
                result: test_result(),
            })
            .expect("exact pending request should be claimed");
        assert_eq!(ready.pending, "pending");
        assert!(
            residence
                .claim(CurlDnsOwnerCompletion {
                    request_id,
                    result: test_result(),
                })
                .is_none(),
            "late duplicate completion must not recover retired work"
        );
    }

    #[test]
    fn expired_dns_residence_rejects_a_late_completion() {
        let mut residence = CurlDnsOwnerResidence::<u64, _>::default();
        let request_id = 11;
        let now = Instant::now();
        residence.waiting.insert(request_id, ("pending", Some(now)));

        assert_eq!(residence.next_deadline(|pending| pending.1), Some(now));
        assert_eq!(
            residence.take_expired(now, |pending| pending.1),
            [("pending", Some(now))]
        );
        assert!(
            residence
                .claim(CurlDnsOwnerCompletion {
                    request_id,
                    result: test_result(),
                })
                .is_none(),
            "a resolver completion must not recover a timed-out transfer"
        );
    }

    #[test]
    fn queued_stale_completion_does_not_hide_next_ready_request() {
        let mut residence = CurlDnsOwnerResidence::<u64, _>::default();
        let stale_id = 3;
        let ready_id = 4;
        residence.waiting.insert(ready_id, "ready");
        residence
            .completion_tx
            .send(CurlDnsOwnerCompletion {
                request_id: stale_id,
                result: test_result(),
            })
            .expect("stale completion should enter the test queue");
        residence
            .completion_tx
            .send(CurlDnsOwnerCompletion {
                request_id: ready_id,
                result: test_result(),
            })
            .expect("ready completion should enter the test queue");

        let ready = residence
            .try_claim_next()
            .expect("drain should skip stale completion and claim ready work");
        assert_eq!(ready.pending, "ready");
    }

    #[test]
    fn default_residences_share_dns_cache_partition_while_isolated_stays_distinct() {
        let first = CurlDnsOwnerResidence::<u64, ()>::default();
        let second = CurlDnsOwnerResidence::<u64, ()>::default();
        let isolated_a = CurlDnsOwnerResidence::<u64, ()>::with_isolated_partition();
        let isolated_b = CurlDnsOwnerResidence::<u64, ()>::with_isolated_partition();

        assert_eq!(first.partition(), second.partition());
        assert_eq!(first.partition(), shared_dns_cache_partition());
        assert_ne!(isolated_a.partition(), first.partition());
        assert_ne!(isolated_b.partition(), first.partition());
        assert_ne!(isolated_a.partition(), isolated_b.partition());
    }

    #[test]
    fn shared_residences_reuse_cached_dns_while_explicit_partition_isolates_lookup() {
        use std::collections::HashMap;

        use parking_lot::Mutex;

        let cache: Arc<Mutex<HashMap<(DnsCachePartition, DnsTarget), DnsLookupResult>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let upstream_lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make_resolver = || {
            let cache = Arc::clone(&cache);
            let upstream_lookups = Arc::clone(&upstream_lookups);
            move |partition: DnsCachePartition,
                  target: DnsTarget,
                  completion: Box<dyn FnOnce(DnsLookupResult) + Send + 'static>| {
                let key = (partition, target);
                let result = {
                    let mut guard = cache.lock();
                    guard
                        .entry(key)
                        .or_insert_with(|| {
                            upstream_lookups.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            test_result()
                        })
                        .clone()
                };
                completion(result);
            }
        };

        let target = DnsTarget::new("shared-across-contexts.test", 443);

        // Two separate default residences (e.g. two isolated BrowserContexts)
        // hit the same shared DNS partition and trigger only 1 upstream lookup.
        let mut context_a = CurlDnsOwnerResidence::<u64, &'static str>::default();
        context_a.start_with_resolver(1, "ctx-a", target.clone(), None, make_resolver());
        let ready_a = context_a
            .try_claim_next()
            .expect("first context lookup should complete");
        assert_eq!(ready_a.pending, "ctx-a");
        assert!(ready_a.result.is_ok());

        let mut context_b = CurlDnsOwnerResidence::<u64, &'static str>::default();
        context_b.start_with_resolver(2, "ctx-b", target.clone(), None, make_resolver());
        let ready_b = context_b
            .try_claim_next()
            .expect("second context lookup should hit shared DNS cache");
        assert_eq!(ready_b.pending, "ctx-b");
        assert!(ready_b.result.is_ok());
        assert_eq!(
            upstream_lookups.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "second default residence should reuse the shared DNS cache partition"
        );

        // Explicit per-request partition override bypasses the shared partition.
        let explicit_partition = DnsCachePartition::fresh();
        let explicit_policy = CurlDnsResolution::resolve_origin_in_partition(
            target.clone(),
            Vec::new(),
            explicit_partition,
        );
        let (override_target, override_partition) = explicit_policy
            .target_and_partition()
            .expect("explicit policy must retain target and partition");
        assert_eq!(override_partition, Some(explicit_partition));
        context_b.start_with_resolver(
            3,
            "explicit-isolated",
            override_target,
            override_partition,
            make_resolver(),
        );
        assert!(context_b.try_claim_next().is_some());
        assert_eq!(
            upstream_lookups.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "explicit partition override must stay isolated from the shared DNS cache"
        );

        // Explicit isolated residence also uses its own partition.
        let mut isolated = CurlDnsOwnerResidence::<u64, &'static str>::with_isolated_partition();
        isolated.start_with_resolver(4, "isolated-residence", target, None, make_resolver());
        assert!(isolated.try_claim_next().is_some());
        assert_eq!(
            upstream_lookups.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "explicitly isolated residence must not share the default DNS cache"
        );
    }
}
