//! Actual Runtime messages, production handlers, shared session ledger and
//! backend submission/fence hooks. These tests do not emulate the cleanup queue.
#![cfg(not(target_arch = "wasm32"))]

mod deferred_buffer_cleanup_support;

use std::collections::HashSet;
use std::time::Duration;

use deferred_buffer_cleanup_support::{cancel_at_hook, Call, RecordingBackend, SfzFixture};
use tokio::sync::oneshot;
use vibelang_core::handlers::{SamplesHandler, SfzHandler};
use vibelang_core::message::SfzMessage;
use vibelang_core::traits::{BufferAllocator, Samples};
use vibelang_core::types::SfzId;
use vibelang_core::{
    BufferId, BufferRetirementOwner, BufferRetirementPhase, Runtime, SampleConfig, SampleId,
    SampleMessage, SyncMessage,
};

#[derive(Clone, Copy)]
enum Resource {
    Samples,
    SfzUnload,
    SfzDisplace,
}

struct Setup {
    runtime: Runtime<RecordingBackend>,
    backend: RecordingBackend,
    ledger: BufferAllocator,
    named: BufferId,
    original: [BufferId; 3],
    replacement: Vec<BufferId>,
    _fixtures: Vec<SfzFixture>,
}

async fn receipt(runtime: &mut Runtime<RecordingBackend>) -> vibelang_core::Result<()> {
    let (notify, result) = oneshot::channel();
    runtime
        .send(SyncMessage::SyncAndNotify { notify }.into())
        .await
        .unwrap();
    runtime.tick().await;
    tokio::time::timeout(Duration::from_secs(3), result)
        .await
        .unwrap()
        .unwrap()
}

async fn setup(resource: Resource) -> Setup {
    let backend = RecordingBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let capacity = if matches!(resource, Resource::SfzDisplace) {
        7
    } else {
        4
    };
    let ledger = BufferAllocator::new(0, capacity);
    runtime.state().write().await.buffer_ids = ledger.clone();
    let named = ledger.named("persistent_scratch").unwrap();
    let mut fixtures = Vec::new();
    let mut replacement = Vec::new();
    let original = match resource {
        Resource::Samples => {
            for id in [SampleId(1), SampleId(2), SampleId(3)] {
                runtime
                    .send(
                        SampleMessage::Load {
                            id,
                            config: SampleConfig::new(format!("sample-{}.wav", id.raw())),
                        }
                        .into(),
                    )
                    .await
                    .unwrap();
            }
            runtime.tick().await;
            receipt(&mut runtime).await.unwrap();
            let state = runtime.state().read().await;
            let buffers = [
                state.samples[&SampleId(1)].buffer_id,
                state.samples[&SampleId(2)].buffer_id,
                state.samples[&SampleId(3)].buffer_id,
            ];
            drop(state);
            for id in [SampleId(1), SampleId(2), SampleId(3)] {
                runtime
                    .send(SampleMessage::Free { id }.into())
                    .await
                    .unwrap();
            }
            buffers
        }
        Resource::SfzUnload | Resource::SfzDisplace => {
            let fixture = SfzFixture::new("old");
            runtime
                .send(
                    SfzMessage::Load {
                        id: SfzId(17),
                        path: fixture.path(),
                    }
                    .into(),
                )
                .await
                .unwrap();
            runtime.tick().await;
            receipt(&mut runtime).await.unwrap();
            let state = runtime.state().read().await;
            let regions = &state.sfz_instruments[&SfzId(17)].regions;
            assert_eq!(regions.len(), 4);
            let buffers = [
                regions[0].buffer_id,
                regions[1].buffer_id,
                regions[2].buffer_id,
            ];
            assert_eq!(regions[3].buffer_id, buffers[0]);
            drop(state);
            fixtures.push(fixture);
            match resource {
                Resource::SfzUnload => runtime
                    .send(SfzMessage::Unload { id: SfzId(17) }.into())
                    .await
                    .unwrap(),
                Resource::SfzDisplace => {
                    let fixture = SfzFixture::new("new");
                    runtime
                        .send(
                            SfzMessage::Load {
                                id: SfzId(17),
                                path: fixture.path(),
                            }
                            .into(),
                        )
                        .await
                        .unwrap();
                    fixtures.push(fixture);
                }
                Resource::Samples => unreachable!(),
            }
            buffers
        }
    };
    // Start a clean, literal cleanup transcript before public removal/displacement.
    backend.reset_calls();
    runtime.tick().await;
    {
        let state = runtime.state().read().await;
        assert_eq!(
            state
                .retiring_buffers
                .iter()
                .map(|entry| entry.buffer_id)
                .collect::<Vec<_>>(),
            original
        );
        assert!(state
            .retiring_buffers
            .iter()
            .all(|entry| entry.phase == BufferRetirementPhase::PreFree));
        if matches!(resource, Resource::Samples) {
            assert!(state.samples.is_empty());
        } else if matches!(resource, Resource::SfzUnload) {
            assert!(state.sfz_instruments.is_empty());
        } else {
            replacement = state.sfz_instruments[&SfzId(17)].regions[..3]
                .iter()
                .map(|r| r.buffer_id)
                .collect();
            assert!(replacement.iter().all(|id| !original.contains(id)));
        }
    }
    assert_eq!(original.iter().copied().collect::<HashSet<_>>().len(), 3);
    assert!(!original.contains(&named));
    assert!(
        ledger.alloc().is_none(),
        "all named/general IDs remain reserved during reader grace"
    );
    assert!(
        backend.calls().is_empty(),
        "public unload/displacement must not free live readers immediately"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    runtime.tick().await;
    assert!(
        backend.calls().is_empty(),
        "native 500ms grace is preserved"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    Setup {
        runtime,
        backend,
        ledger,
        named,
        original,
        replacement,
        _fixtures: fixtures,
    }
}

#[derive(Clone, Copy)]
enum Pause {
    PreFree,
    Free,
    PostFree,
}

async fn healthy_cancellation(resource: Resource, pause: Pause) {
    let mut s = setup(resource).await;
    let [first, second, third] = s.original;
    let (call, phase) = match pause {
        Pause::PreFree => (Call::Sync(3), BufferRetirementPhase::PreFree),
        Pause::Free => (Call::Free(second), BufferRetirementPhase::Free),
        Pause::PostFree => (Call::Sync(4), BufferRetirementPhase::PostFree),
    };
    let hook = s.backend.suspend(call);
    cancel_at_hook(s.runtime.tick(), &hook).await;
    let prefix = [Call::Sync(1), Call::Free(first), Call::Sync(2)];
    assert_eq!(&s.backend.calls()[..3], &prefix);
    assert_eq!(s.backend.completions(Call::Sync(1)), 1);
    assert_eq!(s.backend.completions(Call::Free(first)), 1);
    assert_eq!(s.backend.completions(Call::Sync(2)), 1);
    assert_eq!(s.backend.destructions(first), 1);
    assert_eq!(
        s.backend.destructions(second),
        0,
        "a sent free is not backend destruction proof"
    );
    assert_eq!(s.backend.destructions(third), 0);
    assert!(
        !s.backend.calls().contains(&Call::Free(third)),
        "third cleanup was actually unattempted"
    );
    assert!(
        s.backend.calls().contains(&call),
        "selected hook was actually reached"
    );
    {
        let state = s.runtime.state().read().await;
        assert_eq!(
            state
                .retiring_buffers
                .iter()
                .map(|e| (e.buffer_id, e.phase))
                .collect::<Vec<_>>(),
            vec![(second, phase), (third, BufferRetirementPhase::PreFree)]
        );
        let expected_owner = if matches!(resource, Resource::Samples) {
            BufferRetirementOwner::Sample(SampleId(2))
        } else {
            BufferRetirementOwner::Sfz(SfzId(17))
        };
        assert_eq!(state.retiring_buffers[0].owner, expected_owner);
    }
    // Reserve the confirmed prefix again BEFORE cleanup recovery. A stale retry
    // must neither free it again nor return this new reservation to the pool.
    assert_eq!(s.ledger.alloc(), Some(first.raw()));
    assert!(s.ledger.alloc().is_none());
    s.backend.resume(call);
    match resource {
        Resource::Samples => {
            let reconstructed =
                SamplesHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
            reconstructed.tick().await;
            reconstructed.tick().await;
        }
        Resource::SfzUnload | Resource::SfzDisplace => {
            let reconstructed =
                SfzHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
            reconstructed.tick().await;
            reconstructed.tick().await;
        }
    }
    assert!(s.runtime.state().read().await.retiring_buffers.is_empty());
    assert_eq!(s.backend.completions(Call::Free(first)), 1);
    assert_eq!(s.backend.completions(Call::Free(second)), 1);
    assert_eq!(s.backend.completions(Call::Free(third)), 1);
    for id in s.original {
        assert_eq!(s.backend.destructions(id), 1);
    }
    assert_eq!(s.backend.live(), s.replacement.iter().copied().collect());
    let available = HashSet::from([s.ledger.alloc().unwrap(), s.ledger.alloc().unwrap()]);
    assert_eq!(available, HashSet::from([second.raw(), third.raw()]));
    assert!(
        s.ledger.alloc().is_none(),
        "no original, named or replacement reservation returned twice"
    );
    assert_eq!(s.ledger.named("persistent_scratch").unwrap(), s.named);
    receipt(&mut s.runtime).await.unwrap();
}

#[tokio::test]
async fn runtime_samples_keep_second_pre_free_fence_and_unattempted_third() {
    healthy_cancellation(Resource::Samples, Pause::PreFree).await;
}
#[tokio::test]
async fn runtime_samples_keep_second_submitted_free_and_unattempted_third() {
    healthy_cancellation(Resource::Samples, Pause::Free).await;
}
#[tokio::test]
async fn runtime_samples_keep_second_post_free_proof_without_repeating_free() {
    healthy_cancellation(Resource::Samples, Pause::PostFree).await;
}
#[tokio::test]
async fn runtime_sfz_unload_keeps_second_pre_free_fence_and_unique_region_owners() {
    healthy_cancellation(Resource::SfzUnload, Pause::PreFree).await;
}
#[tokio::test]
async fn runtime_sfz_unload_keeps_second_submitted_free_and_unattempted_third() {
    healthy_cancellation(Resource::SfzUnload, Pause::Free).await;
}
#[tokio::test]
async fn runtime_sfz_unload_keeps_second_post_free_proof_without_repeating_free() {
    healthy_cancellation(Resource::SfzUnload, Pause::PostFree).await;
}
#[tokio::test]
async fn runtime_sfz_displacement_keeps_old_pre_free_owner_and_new_materialization() {
    healthy_cancellation(Resource::SfzDisplace, Pause::PreFree).await;
}
#[tokio::test]
async fn runtime_sfz_displacement_keeps_old_free_owner_and_new_materialization() {
    healthy_cancellation(Resource::SfzDisplace, Pause::Free).await;
}
#[tokio::test]
async fn runtime_sfz_displacement_keeps_old_post_free_proof_and_new_materialization() {
    healthy_cancellation(Resource::SfzDisplace, Pause::PostFree).await;
}

#[derive(Clone, Copy)]
enum Failure {
    PreFree,
    Free,
    PostFree,
}

async fn failure_then_cancellation(resource: Resource, failure: Failure, pause_free: bool) {
    let mut s = setup(resource).await;
    let [first, second, third] = s.original;
    let (fault, failed_phase, second_post_sync) = match failure {
        Failure::PreFree => (Call::Sync(1), BufferRetirementPhase::PreFree, 3),
        Failure::Free => (Call::Free(first), BufferRetirementPhase::Free, 3),
        Failure::PostFree => (Call::Sync(2), BufferRetirementPhase::PostFree, 4),
    };
    s.backend.fail_once(fault, "first_buffer_one_shot_failure");
    let call = if pause_free {
        Call::Free(second)
    } else {
        Call::Sync(second_post_sync)
    };
    let hook = s.backend.suspend(call);
    cancel_at_hook(s.runtime.tick(), &hook).await;
    assert_eq!(
        s.backend.consumed(),
        vec![fault],
        "one-shot fault must be consumed before cancellation"
    );
    assert!(s.backend.calls().contains(&call));
    assert!(!s.backend.calls().contains(&Call::Free(third)));
    assert!(
        s.ledger.alloc().is_none(),
        "failed/in-flight/unattempted IDs remain reserved"
    );
    {
        let state = s.runtime.state().read().await;
        assert_eq!(
            state
                .retiring_buffers
                .iter()
                .map(|e| e.buffer_id)
                .collect::<Vec<_>>(),
            s.original
        );
        assert_eq!(state.retiring_buffers[0].phase, failed_phase);
        assert_eq!(
            state.retiring_buffers[1].phase,
            if pause_free {
                BufferRetirementPhase::Free
            } else {
                BufferRetirementPhase::PostFree
            }
        );
        assert_eq!(
            state.retiring_buffers[2].phase,
            BufferRetirementPhase::PreFree
        );
        assert!(state.buffer_ids.is_uncertain(first));
    }
    s.backend.resume(call);
    // Cancel a separately reconstructed production handler at the next actual
    // hook too: neither record progress nor earlier diagnostics are local to
    // the original Runtime handler instance.
    let retry_call = if pause_free {
        Call::Free(second)
    } else {
        Call::Sync(second_post_sync + 1)
    };
    let retry_hook = s.backend.suspend(retry_call);
    match resource {
        Resource::Samples => {
            let reconstructed =
                SamplesHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
            cancel_at_hook(reconstructed.tick(), &retry_hook).await;
        }
        Resource::SfzUnload | Resource::SfzDisplace => {
            let reconstructed =
                SfzHandler::new(s.runtime.backend().clone(), s.runtime.state().clone());
            cancel_at_hook(reconstructed.tick(), &retry_hook).await;
        }
    }
    assert_eq!(s.backend.consumed(), vec![fault]);
    assert!(!s.backend.calls().contains(&Call::Free(third)));
    assert!(s.ledger.alloc().is_none());
    s.backend.resume(retry_call);
    // First failure is still in its retry backoff. Recovery must independently
    // retire second/third and deliver the original observed error exactly once.
    let error = receipt(&mut s.runtime).await.unwrap_err();
    let message = error.to_string();
    assert_eq!(message.matches("first_buffer_one_shot_failure").count(), 1);
    let failed_phase_name = match failure {
        Failure::PreFree => "PreFree",
        Failure::Free => "Free",
        Failure::PostFree => "PostFree",
    };
    assert!(message.contains(&format!(
        "buffer {first} {failed_phase_name} retirement retained for retry: backend error: first_buffer_one_shot_failure"
    )));
    assert!(message.contains(if matches!(resource, Resource::Samples) {
        "Sample"
    } else {
        "Sfz"
    }));
    assert_eq!(s.backend.destructions(second), 1);
    assert_eq!(s.backend.destructions(third), 1);
    tokio::time::sleep(Duration::from_millis(550)).await;
    receipt(&mut s.runtime).await.unwrap();
    receipt(&mut s.runtime).await.unwrap();
    assert!(s.runtime.state().read().await.retiring_buffers.is_empty());
    for id in s.original {
        assert_eq!(s.backend.destructions(id), 1);
    }
    assert_eq!(
        s.backend.completions(Call::Free(first)),
        1,
        "confirmed free prefix is not repeated after failed proof"
    );
    assert_eq!(s.backend.completions(Call::Free(second)), 1);
    assert_eq!(s.backend.completions(Call::Free(third)), 1);
    assert_eq!(s.backend.live(), s.replacement.iter().copied().collect());
    let released = HashSet::from([
        s.ledger.alloc().unwrap(),
        s.ledger.alloc().unwrap(),
        s.ledger.alloc().unwrap(),
    ]);
    assert_eq!(
        released,
        s.original.map(|id| id.raw()).into_iter().collect()
    );
    assert!(s.ledger.alloc().is_none());
    assert_eq!(s.ledger.named("persistent_scratch").unwrap(), s.named);
}

#[tokio::test]
async fn sample_first_pre_free_error_survives_later_actual_free_cancellation_and_receipt() {
    failure_then_cancellation(Resource::Samples, Failure::PreFree, true).await;
}
#[tokio::test]
async fn sample_first_free_error_survives_later_post_free_cancellation_and_receipt() {
    failure_then_cancellation(Resource::Samples, Failure::Free, false).await;
}
#[tokio::test]
async fn sample_first_post_free_error_survives_later_actual_free_cancellation_and_receipt() {
    failure_then_cancellation(Resource::Samples, Failure::PostFree, true).await;
}
#[tokio::test]
async fn sfz_unload_first_free_error_survives_later_post_free_cancellation_and_receipt() {
    failure_then_cancellation(Resource::SfzUnload, Failure::Free, false).await;
}
#[tokio::test]
async fn sfz_displacement_first_proof_error_survives_later_actual_free_cancellation_and_receipt() {
    failure_then_cancellation(Resource::SfzDisplace, Failure::PostFree, true).await;
}

async fn state_contention(resource: Resource) {
    let mut s = setup(resource).await;
    let shared = s.runtime.state().clone();
    let guard = shared.write().await;
    let before = guard
        .retiring_buffers
        .iter()
        .map(|e| (e.buffer_id, e.owner, e.phase))
        .collect::<Vec<_>>();
    match resource {
        Resource::Samples => {
            let reconstructed = SamplesHandler::new(s.runtime.backend().clone(), shared.clone());
            let mut tick = Box::pin(reconstructed.tick());
            assert!(
                futures::poll!(&mut tick).is_pending(),
                "actual State write acquisition must be Pending"
            );
            drop(tick);
        }
        Resource::SfzUnload | Resource::SfzDisplace => {
            let reconstructed = SfzHandler::new(s.runtime.backend().clone(), shared.clone());
            let mut tick = Box::pin(reconstructed.tick());
            assert!(
                futures::poll!(&mut tick).is_pending(),
                "actual State write acquisition must be Pending"
            );
            drop(tick);
        }
    }
    assert_eq!(
        guard
            .retiring_buffers
            .iter()
            .map(|e| (e.buffer_id, e.owner, e.phase))
            .collect::<Vec<_>>(),
        before
    );
    assert!(s.backend.calls().is_empty());
    assert!(s.ledger.alloc().is_none());
    drop(guard);
    receipt(&mut s.runtime).await.unwrap();
    assert!(shared.read().await.retiring_buffers.is_empty());
    for id in s.original {
        assert_eq!(s.backend.destructions(id), 1);
    }
}

#[tokio::test]
async fn shared_sample_handler_state_contention_pending_cancellation_preserves_all_records() {
    state_contention(Resource::Samples).await;
}
#[tokio::test]
async fn shared_sfz_handler_state_contention_pending_cancellation_preserves_all_records() {
    state_contention(Resource::SfzDisplace).await;
}

#[tokio::test]
async fn sample_displacement_reconstructed_handler_preserves_old_reader_grace_and_new_buffer() {
    let backend = RecordingBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let ledger = BufferAllocator::new(0, 3);
    runtime.state().write().await.buffer_ids = ledger.clone();
    let named = ledger.named("scratch").unwrap();
    let id = SampleId(9);
    runtime
        .send(
            SampleMessage::Load {
                id,
                config: SampleConfig::new("old.wav"),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let old = runtime.state().read().await.samples[&id].buffer_id;
    runtime
        .send(
            SampleMessage::Load {
                id,
                config: SampleConfig::new("new.wav"),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    let new = runtime.state().read().await.samples[&id].buffer_id;
    assert_ne!(old, new);
    assert!(![old, new].contains(&named));
    assert!(ledger.alloc().is_none());
    assert_eq!(
        backend
            .loads()
            .iter()
            .map(|(buffer, _)| *buffer)
            .collect::<Vec<_>>(),
        vec![old, new]
    );
    let reconstructed = SamplesHandler::new(runtime.backend().clone(), runtime.state().clone());
    reconstructed.tick().await;
    assert_eq!(backend.live(), HashSet::from([old, new]));
    tokio::time::sleep(Duration::from_millis(550)).await;
    let hook = backend.suspend(Call::Sync(2));
    cancel_at_hook(reconstructed.tick(), &hook).await;
    assert_eq!(
        runtime.state().read().await.retiring_buffers[0].phase,
        BufferRetirementPhase::PostFree
    );
    assert_eq!(backend.destructions(old), 0);
    assert!(ledger.alloc().is_none());
    backend.resume(Call::Sync(2));
    // A third independently constructed handler sees the original proof owner.
    SamplesHandler::new(runtime.backend().clone(), runtime.state().clone())
        .tick()
        .await;
    assert_eq!(backend.live(), HashSet::from([new]));
    assert_eq!(backend.destructions(old), 1);
    assert_eq!(backend.completions(Call::Free(old)), 1);
    assert_eq!(reconstructed.info(id).await.unwrap().buffer_id, new);
    assert_eq!(ledger.alloc(), Some(old.raw()));
    reconstructed.tick().await;
    assert!(ledger.alloc().is_none());
}

#[tokio::test]
async fn sample_failure_transfers_before_later_sfz_cancellation_and_receipt_acknowledges_once() {
    let backend = RecordingBackend::default();
    let mut runtime = Runtime::new(backend.clone());
    let ledger = BufferAllocator::new(0, 7);
    runtime.state().write().await.buffer_ids = ledger.clone();
    let named = ledger.named("scratch").unwrap();
    for id in [SampleId(1), SampleId(2), SampleId(3)] {
        runtime
            .send(
                SampleMessage::Load {
                    id,
                    config: SampleConfig::new(format!("{id}.wav")),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    let fixture = SfzFixture::new("mixed");
    runtime
        .send(
            SfzMessage::Load {
                id: SfzId(17),
                path: fixture.path(),
            }
            .into(),
        )
        .await
        .unwrap();
    runtime.tick().await;
    receipt(&mut runtime).await.unwrap();
    let state = runtime.state().read().await;
    let samples = [
        state.samples[&SampleId(1)].buffer_id,
        state.samples[&SampleId(2)].buffer_id,
        state.samples[&SampleId(3)].buffer_id,
    ];
    let sfz = [
        state.sfz_instruments[&SfzId(17)].regions[0].buffer_id,
        state.sfz_instruments[&SfzId(17)].regions[1].buffer_id,
        state.sfz_instruments[&SfzId(17)].regions[2].buffer_id,
    ];
    drop(state);
    backend.reset_calls();
    for id in [SampleId(1), SampleId(2), SampleId(3)] {
        runtime
            .send(SampleMessage::Free { id }.into())
            .await
            .unwrap();
    }
    runtime
        .send(SfzMessage::Unload { id: SfzId(17) }.into())
        .await
        .unwrap();
    runtime.tick().await;
    assert!(ledger.alloc().is_none());
    assert!(backend.calls().is_empty());
    tokio::time::sleep(Duration::from_millis(550)).await;
    let fault = Call::Free(samples[0]);
    backend.fail_once(fault, "sample_error_before_sfz_cancellation");
    let call = Call::Free(sfz[1]);
    let hook = backend.suspend(call);
    cancel_at_hook(runtime.tick(), &hook).await;
    assert_eq!(backend.consumed(), vec![fault]);
    assert!(backend.calls().contains(&call));
    assert!(!backend.calls().contains(&Call::Free(sfz[2])));
    let state = runtime.state().read().await;
    assert_eq!(
        state
            .retiring_buffers
            .iter()
            .map(|e| e.buffer_id)
            .collect::<Vec<_>>(),
        vec![samples[0], sfz[1], sfz[2]]
    );
    assert_eq!(state.retiring_buffers[1].phase, BufferRetirementPhase::Free);
    drop(state);
    backend.resume(call);
    let error = receipt(&mut runtime).await.unwrap_err();
    assert_eq!(
        error
            .to_string()
            .matches("sample_error_before_sfz_cancellation")
            .count(),
        1
    );
    tokio::time::sleep(Duration::from_millis(550)).await;
    receipt(&mut runtime).await.unwrap();
    receipt(&mut runtime).await.unwrap();
    assert!(runtime.state().read().await.retiring_buffers.is_empty());
    for id in samples.into_iter().chain(sfz) {
        assert_eq!(backend.destructions(id), 1);
    }
    assert!(backend.live().is_empty());
    let released: HashSet<_> = (0..6).map(|_| ledger.alloc().unwrap()).collect();
    assert_eq!(released.len(), 6);
    assert!(!released.contains(&named.raw()));
    assert!(ledger.alloc().is_none());
}
