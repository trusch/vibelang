//! Independent buffer submission/proof observations, with the inherited node
//! backend delegated through the actual Backend trait (including retire_node).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::{Notify, Semaphore};
use vibelang_core::compat::Instant;
use vibelang_core::{AddAction, Backend, BufferId, BufferInfo, NodeId, ParamMap};

use super::runtime_backend::RecordedBackend;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Operation {
    NodeFree(NodeId),
    BufferFree(BufferId),
    Fence(u32),
    BufferProof(BufferId),
    Load(PathBuf),
}

pub struct Hook {
    pub entered: Notify,
    release: Semaphore,
}

impl Hook {
    pub fn release(&self) {
        self.release.add_permits(1);
    }
}

#[derive(Default)]
struct Trace {
    attempts: Vec<Operation>,
    completed: Vec<Operation>,
    faults: HashMap<Operation, &'static str>,
    consumed: Vec<(Operation, &'static str)>,
    hooks: HashMap<Operation, Arc<Hook>>,
    buffers: HashMap<BufferId, Vec<f32>>,
    submitted: HashSet<BufferId>,
    destroyed: Vec<BufferId>,
    allocations: Vec<BufferId>,
    fence: u32,
}

#[derive(Clone, Default)]
pub struct ExtensionBackend {
    pub nodes: RecordedBackend,
    trace: Arc<Mutex<Trace>>,
}

impl ExtensionBackend {
    pub fn suspend(&self, operation: Operation) -> Arc<Hook> {
        let hook = Arc::new(Hook {
            entered: Notify::new(),
            release: Semaphore::new(0),
        });
        assert!(self
            .trace
            .lock()
            .unwrap()
            .hooks
            .insert(operation, hook.clone())
            .is_none());
        hook
    }

    pub fn unsuspend(&self, operation: &Operation) {
        assert!(self.trace.lock().unwrap().hooks.remove(operation).is_some());
    }

    pub fn fail_once(&self, operation: Operation, error: &'static str) {
        assert!(self
            .trace
            .lock()
            .unwrap()
            .faults
            .insert(operation, error)
            .is_none());
    }

    pub fn consumed(&self) -> Vec<(Operation, &'static str)> {
        self.trace.lock().unwrap().consumed.clone()
    }

    pub fn attempts(&self) -> Vec<Operation> {
        self.trace.lock().unwrap().attempts.clone()
    }

    pub fn completions(&self, operation: &Operation) -> usize {
        self.trace
            .lock()
            .unwrap()
            .completed
            .iter()
            .filter(|actual| *actual == operation)
            .count()
    }

    pub fn destructions(&self, id: BufferId) -> usize {
        self.trace
            .lock()
            .unwrap()
            .destroyed
            .iter()
            .filter(|actual| **actual == id)
            .count()
    }

    pub fn buffers(&self) -> HashMap<BufferId, Vec<f32>> {
        self.trace.lock().unwrap().buffers.clone()
    }

    pub fn fill(&self, id: BufferId, value: f32) {
        self.trace
            .lock()
            .unwrap()
            .buffers
            .get_mut(&id)
            .unwrap()
            .fill(value);
    }

    pub fn allocations(&self, id: BufferId) -> usize {
        self.trace
            .lock()
            .unwrap()
            .allocations
            .iter()
            .filter(|actual| **actual == id)
            .count()
    }

    pub fn begin_transcript(&self) {
        let mut trace = self.trace.lock().unwrap();
        assert!(trace.submitted.is_empty());
        trace.attempts.clear();
        trace.completed.clear();
        trace.fence = 0;
    }

    async fn observe(&self, operation: Operation) -> Result<(), std::io::Error> {
        let (fault, hook) = {
            let mut trace = self.trace.lock().unwrap();
            trace.attempts.push(operation.clone());
            let fault = trace.faults.remove(&operation);
            if let Some(error) = fault {
                trace.consumed.push((operation.clone(), error));
            }
            (fault, trace.hooks.get(&operation).cloned())
        };
        if let Some(error) = fault {
            return Err(std::io::Error::other(error));
        }
        if let Some(hook) = hook {
            hook.entered.notify_one();
            hook.release.acquire().await.unwrap().forget();
        }
        self.trace.lock().unwrap().completed.push(operation);
        Ok(())
    }

    fn allocate(&self, id: BufferId, frames: u32, channels: u16) -> BufferInfo {
        let mut trace = self.trace.lock().unwrap();
        assert!(
            trace
                .buffers
                .insert(id, vec![0.0; frames as usize * channels as usize])
                .is_none(),
            "overwrote a live allocation {id}"
        );
        trace.allocations.push(id);
        BufferInfo {
            frames,
            channels,
            sample_rate: 48000.0,
        }
    }
}

#[async_trait]
impl Backend for ExtensionBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, name: &str, bytes: &[u8]) -> Result<(), Self::Error> {
        self.nodes.load_synthdef(name, bytes).await
    }
    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.nodes
            .create_synth(def, node, target, action, params)
            .await
    }
    async fn create_synth_at(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        action: AddAction,
        params: &ParamMap,
        buses: &[(String, u32)],
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.nodes
            .create_synth_at(def, node, target, action, params, buses, at)
            .await
    }
    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        action: AddAction,
    ) -> Result<(), Self::Error> {
        self.nodes.create_group(node, target, action).await
    }
    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.observe(Operation::NodeFree(node)).await?;
        self.nodes.free_node(node).await
    }
    fn node_has_ended(&self, node: NodeId) -> bool {
        self.nodes.node_has_ended(node)
    }
    async fn run_node(&self, node: NodeId, running: bool) -> Result<(), Self::Error> {
        self.nodes.run_node(node, running).await
    }
    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        self.nodes.set_param(node, param, value).await
    }
    async fn set_param_at(
        &self,
        node: NodeId,
        param: &str,
        value: f32,
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.nodes.set_param_at(node, param, value, at).await
    }
    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.nodes.map_param_to_bus(node, param, bus).await
    }
    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error> {
        let info = self.allocate(id, 4800, 1);
        self.observe(Operation::Load(path.to_path_buf())).await?;
        Ok(info)
    }
    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        Ok(self.allocate(id, frames, channels))
    }
    async fn write_buffer(&self, _: BufferId, _: &Path) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error> {
        // A command can have been submitted even if its future is cancelled.
        // Only sync completion below proves backend destruction in this model.
        self.trace.lock().unwrap().submitted.insert(id);
        self.observe(Operation::BufferFree(id)).await
    }
    async fn sync(&self) -> Result<(), Self::Error> {
        let fence = {
            let mut trace = self.trace.lock().unwrap();
            trace.fence += 1;
            trace.fence
        };
        self.observe(Operation::Fence(fence)).await?;
        self.nodes.sync().await?;
        let mut submitted: Vec<_> = self
            .trace
            .lock()
            .unwrap()
            .submitted
            .iter()
            .copied()
            .collect();
        submitted.sort_by_key(|id| id.raw());
        for id in submitted {
            self.observe(Operation::BufferProof(id)).await?;
            let mut trace = self.trace.lock().unwrap();
            if trace.buffers.remove(&id).is_some() {
                trace.destroyed.push(id);
            }
            trace.submitted.remove(&id);
        }
        Ok(())
    }
    fn current_time(&self) -> Instant {
        self.nodes.current_time()
    }
}
