//! Consumers may finish before the jobs that emitted their metadata.
//! Only release the index entry after *all* those jobs succeeded. Keep
//! pending records outside the shared index and scoped to a single attempt.

use super::*;

#[derive(Default)]
pub(super) enum Attempt {
    #[default]
    Active,
    Abandoned,
}

#[derive(Default)]
pub(super) struct Pipeline {
    pub(super) completed: BTreeSet<UnitIndex>,
    waiting: BTreeMap<UnitIndex, Pending>,
    // Index only unfinished edges. A completion should not rescan every
    // consumer's entire transitive dependency set.
    dependents: BTreeMap<UnitIndex, Vec<UnitIndex>>,
}

struct Pending {
    remaining: usize,
    report: Option<Arc<report::Deferred>>,
    key: LookupKey,
    candidate: Candidate,
    validation: Box<Validation>,
}

// Never retain a Request here: its Arc<UnitCache> would form a cycle.
pub(super) struct Validation {
    consumer: UnitIndex,
    inputs: dependencies::Inputs,
    digest: ContentHash,
    package: PathBuf,
    excluded: Vec<PathBuf>,
    checkout: Option<PathBuf>,
    sources: PackageSources,
}

impl Validation {
    pub(super) fn capture(request: Request) -> Box<Self> {
        let recipe = request.recipe;
        Box::new(Self {
            consumer: recipe.unit,
            inputs: recipe.dependencies,
            digest: request.dependencies.digest,
            package: recipe.package,
            excluded: recipe.excluded,
            checkout: recipe.checkout,
            sources: request.sources,
        })
    }

    fn unchanged(&self, cache: &UnitCache) -> bool {
        self.inputs
            .snapshot(cache)
            .is_some_and(|s| s.digest == self.digest)
            && unchanged_inputs(
                &self.package,
                &self.excluded,
                self.checkout.as_deref(),
                &self.sources,
            )
    }
}

impl UnitCache {
    /// Called by the scheduler, which also owns terminal producer events.
    pub(crate) fn abandon_attempt(&self) {
        *self.admission.write().unwrap() = Attempt::Abandoned;
        let mut pipeline = self.pipeline.lock().unwrap();
        pipeline.waiting.clear();
        pipeline.dependents.clear();
    }

    pub(crate) fn waiting_for_inputs(&self, consumer: UnitIndex) -> bool {
        self.pipeline
            .lock()
            .unwrap()
            .waiting
            .contains_key(&consumer)
    }

    pub(super) fn defer(
        &self,
        key: LookupKey,
        candidate: Candidate,
        validation: Box<Validation>,
        report: Option<&report::Measurement>,
    ) -> PublicationStatus {
        let mut pipeline = self.pipeline.lock().unwrap();
        // A producer may have finished since the last check in the worker.
        let Pipeline {
            completed,
            waiting,
            dependents,
        } = &mut *pipeline;
        let consumer = validation.consumer;
        let mut remaining = 0;
        for &producer in validation.inputs.producers.difference(completed) {
            dependents.entry(producer).or_default().push(consumer);
            remaining += 1;
        }
        if remaining != 0 {
            let previous = waiting.insert(
                consumer,
                Pending {
                    remaining,
                    report: report.map(report::Measurement::defer),
                    key,
                    candidate,
                    validation,
                },
            );
            debug_assert!(previous.is_none());
            return PublicationStatus::Deferred;
        }
        drop(pipeline);
        if validation.unchanged(self) {
            self.publish(key, candidate)
        } else {
            PublicationStatus::ChangedInputs
        }
    }

    pub(super) fn complete_producer(&self, index: UnitIndex) -> bool {
        let mut pipeline = self.pipeline.lock().unwrap();
        if !pipeline.completed.insert(index) {
            return false;
        }
        let mut ready = Vec::new();
        if let Some(consumers) = pipeline.dependents.remove(&index) {
            for consumer in consumers {
                let entry = pipeline.waiting.get_mut(&consumer).unwrap();
                entry.remaining -= 1;
                if entry.remaining == 0 {
                    ready.push(pipeline.waiting.remove(&consumer).unwrap());
                }
            }
        }
        drop(pipeline);
        for pending in ready {
            let status = if pending.validation.unchanged(self) {
                self.publish(pending.key, pending.candidate)
            } else {
                PublicationStatus::ChangedInputs
            };
            if let Some(report) = pending.report {
                report.resolve(status);
            }
            tracing::trace!(key = %pending.key, ?status, "completed deferred publication");
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise the actual index and input verification, controlling terminal
    // events directly instead of racing rustc's metadata and link stages.
    fn setup() -> (tempfile::TempDir, Arc<UnitCache>, LookupKey, Candidate) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("store")).unwrap());
        let (entry, _pin) = store
            .write_manifest(&serde_json::json!({"files":{}}))
            .unwrap();
        let cache = Arc::new(UnitCache {
            report: None,
            host_link_id: None,
            macro_id: None,
            generated_packages: Default::default(),
            excluded: Default::default(),
            compilations: Default::default(),
            scripts: Default::default(),
            persistence: None,
            publication_wait: None,
            lookups: Default::default(),
            store,
            toolchains: Default::default(),
            pipeline: Default::default(),
            admission: Default::default(),
            artifacts: Default::default(),
            mentions: Default::default(),
            inherited: Default::default(),
        });
        (
            dir,
            cache,
            LookupKey::from_hash(entry),
            Candidate::unconditional(entry),
        )
    }

    #[test]
    fn provisional_publication() {
        enum Finish {
            Success,
            Failure,
            Edited,
            Retry,
            DuringCapture,
        }
        for case in [
            Finish::Success,
            Finish::Failure,
            Finish::Edited,
            Finish::Retry,
            Finish::DuringCapture,
        ] {
            let (dir, cache, key, candidate) = setup();
            let package = dir.path().join("package");
            fs::create_dir(&package).unwrap();
            let source = package.join("lib.rs");
            fs::write(&source, "before").unwrap();
            let inputs = dependencies::Inputs::for_test([UnitIndex(1), UnitIndex(2)]);
            let digest = inputs.snapshot(&cache).unwrap().digest;
            let validation = Box::new(Validation {
                consumer: UnitIndex(3),
                inputs,
                digest,
                sources: package_snapshot(&package, &[], None).unwrap(),
                package,
                excluded: vec![],
                checkout: None,
            });
            let publish = |validation| {
                Publication {
                    cache: cache.clone(),
                    key,
                    candidate: candidate.clone(),
                    validation,
                }
                .publish(None)
            };
            let available = || {
                !cache
                    .store
                    .current_index(key)
                    .unwrap()
                    .candidates
                    .is_empty()
            };
            cache.completed(UnitIndex(1));
            if matches!(case, Finish::DuringCapture) {
                cache.completed(UnitIndex(2));
                fs::write(source, "after").unwrap();
                assert!(matches!(
                    publish(Some(validation)),
                    PublicationStatus::ChangedInputs
                ));
                assert!(!available());
                continue;
            }
            assert!(matches!(
                publish(Some(validation)),
                PublicationStatus::Deferred
            ));
            cache.completed(UnitIndex(3));
            assert!(cache.waiting_for_inputs(UnitIndex(3)));
            assert!(!available());
            match case {
                Finish::Failure => {
                    cache.reset_attempt();
                    cache.completed(UnitIndex(1));
                }
                Finish::Retry => {
                    cache.abandon_attempt();
                    assert!(matches!(publish(None), PublicationStatus::Abandoned));
                }
                Finish::Edited => fs::write(&source, "after").unwrap(),
                _ => {}
            }
            cache.completed(UnitIndex(2));
            assert!(!cache.waiting_for_inputs(UnitIndex(3)));
            assert_eq!(available(), matches!(case, Finish::Success));
        }
    }
}
