//! Consumers may finish before the jobs that emitted their metadata.
//! Only release the index entry after *all* those jobs succeeded. Keep
//! pending records outside the shared index and scoped to a single attempt.

use super::*;

#[derive(Default)]
pub(super) struct Pipeline {
    pub(super) completed: BTreeSet<UnitIndex>,
    waiting: Vec<Pending>,
}

struct Pending {
    key: LookupKey,
    candidate: Candidate,
    validation: Box<Validation>,
}

// Never retain a Request here: its Arc<UnitCache> would form a cycle.
pub(super) struct Validation {
    inputs: dependencies::Inputs,
    digest: ContentHash,
    package: PathBuf,
    excluded: Vec<PathBuf>,
    checkout: Option<PathBuf>,
    sources: PackageSources,
}

impl Validation {
    pub(super) fn capture(request: Request) -> Option<Box<Self>> {
        let recipe = request.recipe;
        if recipe
            .dependencies
            .producers
            .is_subset(&recipe.cache.pipeline.lock().unwrap().completed)
        {
            return None;
        }
        Some(Box::new(Self {
            inputs: recipe.dependencies,
            digest: request.dependencies.digest,
            package: recipe.package,
            excluded: recipe.excluded,
            checkout: recipe.checkout,
            sources: request.sources,
        }))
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
    pub(super) fn defer(
        &self,
        key: LookupKey,
        candidate: Candidate,
        validation: Box<Validation>,
    ) -> PublicationStatus {
        let mut pipeline = self.pipeline.lock().unwrap();
        // A producer may have finished since the last check in the worker.
        if !validation.inputs.producers.is_subset(&pipeline.completed) {
            pipeline.waiting.push(Pending {
                key,
                candidate,
                validation,
            });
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
        let Pipeline { completed, waiting } = &mut *pipeline;
        let ready: Vec<_> = waiting
            .extract_if(.., |p| p.validation.inputs.producers.is_subset(completed))
            .collect();
        drop(pipeline);
        for pending in ready {
            let status = if pending.validation.unchanged(self) {
                self.publish(pending.key, pending.candidate)
            } else {
                PublicationStatus::ChangedInputs
            };
            tracing::trace!(key = %pending.key, ?status, "completed deferred publication");
        }
        true
    }
}
