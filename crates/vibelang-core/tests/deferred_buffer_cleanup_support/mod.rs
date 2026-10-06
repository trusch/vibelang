use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::{Notify, Semaphore};
use vibelang_core::{AddAction, Backend, BufferId, BufferInfo, NodeId, ParamMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Call {
    Free(BufferId),
    Sync(u32),
}

pub struct Hook {
    reached: Notify,
    release: Semaphore,
}

#[derive(Default)]
struct Observations {
    calls: Vec<Call>,
    completed: Vec<Call>,
    loads: Vec<(BufferId, PathBuf)>,
    live: HashSet<BufferId>,
    submitted_frees: HashSet<BufferId>,
    destroyed: Vec<BufferId>,
    sync: u32,
    once: HashMap<Call, &'static str>,
    consumed: Vec<Call>,
    hooks: HashMap<Call, Arc<Hook>>,
}

#[derive(Clone, Default)]
pub struct RecordingBackend(Arc<Mutex<Observations>>);

#[derive(Debug)]
pub struct Fault(&'static str);

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Fault {}

impl RecordingBackend {
    pub fn reset_calls(&self) {
        let mut data = self.0.lock().unwrap();
        assert!(data.submitted_frees.is_empty());
        data.calls.clear();
        data.completed.clear();
        data.sync = 0;
    }

    pub fn suspend(&self, call: Call) -> Arc<Hook> {
        let hook = Arc::new(Hook {
            reached: Notify::new(),
            release: Semaphore::new(0),
        });
        assert!(self
            .0
            .lock()
            .unwrap()
            .hooks
            .insert(call, hook.clone())
            .is_none());
        hook
    }

    pub fn resume(&self, call: Call) {
        self.0
            .lock()
            .unwrap()
            .hooks
            .remove(&call)
            .unwrap()
            .release
            .add_permits(1);
    }

    pub fn fail_once(&self, call: Call, error: &'static str) {
        assert!(self.0.lock().unwrap().once.insert(call, error).is_none());
    }

    pub fn consumed(&self) -> Vec<Call> {
        self.0.lock().unwrap().consumed.clone()
    }

    pub fn calls(&self) -> Vec<Call> {
        self.0.lock().unwrap().calls.clone()
    }

    pub fn completions(&self, call: Call) -> usize {
        self.0
            .lock()
            .unwrap()
            .completed
            .iter()
            .filter(|c| **c == call)
            .count()
    }

    pub fn destructions(&self, id: BufferId) -> usize {
        self.0
            .lock()
            .unwrap()
            .destroyed
            .iter()
            .filter(|b| **b == id)
            .count()
    }

    pub fn live(&self) -> HashSet<BufferId> {
        self.0.lock().unwrap().live.clone()
    }

    pub fn loads(&self) -> Vec<(BufferId, PathBuf)> {
        self.0.lock().unwrap().loads.clone()
    }

    async fn observe(&self, call: Call) -> Result<(), Fault> {
        let (error, hook) = {
            let mut data = self.0.lock().unwrap();
            data.calls.push(call);
            let error = data.once.remove(&call);
            if error.is_some() {
                data.consumed.push(call);
            }
            (error, data.hooks.get(&call).cloned())
        };
        if let Some(error) = error {
            return Err(Fault(error));
        }
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.release.acquire().await.unwrap().forget();
        }
        self.0.lock().unwrap().completed.push(call);
        Ok(())
    }
}

#[async_trait]
impl Backend for RecordingBackend {
    type Error = Fault;

    async fn load_synthdef(&self, _name: &str, _data: &[u8]) -> Result<(), Fault> {
        Ok(())
    }
    async fn create_synth(
        &self,
        _def: &str,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
        _params: &ParamMap,
    ) -> Result<(), Fault> {
        Ok(())
    }
    async fn create_group(
        &self,
        _node: NodeId,
        _target: NodeId,
        _action: AddAction,
    ) -> Result<(), Fault> {
        Ok(())
    }
    async fn free_node(&self, _node: NodeId) -> Result<(), Fault> {
        Ok(())
    }
    async fn run_node(&self, _node: NodeId, _running: bool) -> Result<(), Fault> {
        Ok(())
    }
    async fn set_param(&self, _node: NodeId, _param: &str, _value: f32) -> Result<(), Fault> {
        Ok(())
    }
    async fn map_param_to_bus(&self, _node: NodeId, _param: &str, _bus: u32) -> Result<(), Fault> {
        Ok(())
    }

    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Fault> {
        let mut data = self.0.lock().unwrap();
        assert!(data.live.insert(id), "load overwrote a still-owned buffer");
        data.loads.push((id, path.to_path_buf()));
        Ok(BufferInfo {
            frames: 48000,
            channels: 1,
            sample_rate: 48000.0,
        })
    }
    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Fault> {
        assert!(self.0.lock().unwrap().live.insert(id));
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48000.0,
        })
    }
    async fn write_buffer(&self, _id: BufferId, _path: &Path) -> Result<(), Fault> {
        Ok(())
    }

    async fn free_buffer(&self, id: BufferId) -> Result<(), Fault> {
        // Model a submitted local command before its future completes. A later
        // successful sync, rather than this submission, proves destruction.
        self.0.lock().unwrap().submitted_frees.insert(id);
        self.observe(Call::Free(id)).await
    }

    async fn sync(&self) -> Result<(), Fault> {
        let call = {
            let mut data = self.0.lock().unwrap();
            data.sync += 1;
            Call::Sync(data.sync)
        };
        self.observe(call).await?;
        let mut data = self.0.lock().unwrap();
        let submitted = std::mem::take(&mut data.submitted_frees);
        for id in submitted {
            if data.live.remove(&id) {
                data.destroyed.push(id);
            }
        }
        Ok(())
    }

    fn current_time(&self) -> Instant {
        Instant::now()
    }
}

pub async fn cancel_at_hook<T>(future: impl Future<Output = T>, hook: &Hook) {
    tokio::pin!(future);
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            biased;
            _ = &mut future => panic!("operation completed before selected backend hook"),
            _ = hook.reached.notified() => {},
        }
        // Prove Pending after the actual hook notification, then drop this
        // exact future. The timeout only guards a broken fixture.
        assert!(futures::poll!(&mut future).is_pending());
    })
    .await
    .expect("selected backend hook must be reached");
}

pub struct SfzFixture(PathBuf);
impl SfzFixture {
    pub fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
            ".buffer-retry-fixture-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir(&directory).unwrap();
        let mut sfz = String::new();
        for note in [60, 61, 62] {
            let name = format!("{label}-{note}.wav");
            std::fs::write(directory.join(&name), []).unwrap();
            sfz.push_str(&format!("<region> sample={name} key={note}\n"));
        }
        // A fourth region shares the first buffer: cleanup must deduplicate.
        sfz.push_str(&format!("<region> sample={label}-60.wav key=63\n"));
        std::fs::write(directory.join("instrument.sfz"), sfz).unwrap();
        Self(directory)
    }
    pub fn path(&self) -> PathBuf {
        self.0.join("instrument.sfz")
    }
}
impl Drop for SfzFixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
