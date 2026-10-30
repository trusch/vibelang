//! Recorded backend model for independent public-caller tests. This models
//! completed backend operations; it does not qualify OSC transport or audio.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::{Notify, Semaphore};
use vibelang_core::compat::Instant;
use vibelang_core::{AddAction, Backend, BufferId, BufferInfo, NodeId, ParamMap};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Call {
    LoadSynth(String),
    CreateSynth(String),
    CreateGroup,
    Free(NodeId),
    Proof(NodeId),
    Gate(NodeId),
    Map(String),
    LoadBuffer(String),
    AllocBuffer(BufferId),
    FreeBuffer(BufferId),
    Sync,
}

#[derive(Clone, Debug)]
pub struct Node {
    pub generation: u64,
    pub def: Option<String>,
    pub target: NodeId,
    pub params: ParamMap,
    pub maps: HashMap<String, u32>,
    pub onset: Option<Instant>,
}

#[derive(Clone, Debug)]
pub enum Event {
    Attempt(Call),
    FreeAttempted(NodeId, Option<u64>, Instant),
    Created(NodeId, Node),
    Proven(NodeId, u64),
    GateCompleted(NodeId, Option<Instant>, Instant),
    Mapped(NodeId, String, u32),
    Set(NodeId, String, f32),
    BufferLoaded(BufferId, String),
    BufferFreed(BufferId),
}

pub struct Suspension {
    pub entered: Notify,
    resume: Semaphore,
}

impl Suspension {
    pub fn resume(&self) {
        self.resume.add_permits(1);
    }
}

#[derive(Default)]
struct Recorded {
    events: Vec<Event>,
    nodes: HashMap<NodeId, Node>,
    generations: HashMap<NodeId, u64>,
    ended: HashSet<(NodeId, u64)>,
    pending_frees: Vec<(NodeId, u64)>,
    buffers: HashMap<BufferId, Vec<f32>>,
    faults: HashMap<Call, VecDeque<&'static str>>,
    suspensions: HashMap<Call, Arc<Suspension>>,
}

#[derive(Clone, Default)]
pub struct RecordedBackend(Arc<Mutex<Recorded>>);

impl RecordedBackend {
    pub fn fail_once(&self, call: Call, error: &'static str) {
        self.0
            .lock()
            .unwrap()
            .faults
            .entry(call)
            .or_default()
            .push_back(error);
    }

    pub fn suspend(&self, call: Call) -> Arc<Suspension> {
        let hook = Arc::new(Suspension {
            entered: Notify::new(),
            resume: Semaphore::new(0),
        });
        assert!(self
            .0
            .lock()
            .unwrap()
            .suspensions
            .insert(call, hook.clone())
            .is_none());
        hook
    }

    pub fn unsuspend(&self, call: &Call) {
        self.0.lock().unwrap().suspensions.remove(call);
    }

    async fn attempt(&self, call: Call) -> Result<(), std::io::Error> {
        let hook = {
            let mut state = self.0.lock().unwrap();
            state.events.push(Event::Attempt(call.clone()));
            if let Call::Free(node) = &call {
                let generation = state.nodes.get(node).map(|record| record.generation);
                state
                    .events
                    .push(Event::FreeAttempted(*node, generation, Instant::now()));
            }
            state.suspensions.get(&call).cloned()
        };
        if let Some(hook) = hook {
            hook.entered.notify_one();
            hook.resume.acquire().await.unwrap().forget();
        }
        let fault = self
            .0
            .lock()
            .unwrap()
            .faults
            .get_mut(&call)
            .and_then(VecDeque::pop_front);
        match fault {
            Some(error) => Err(std::io::Error::other(error)),
            None => Ok(()),
        }
    }

    pub fn events(&self) -> Vec<Event> {
        self.0.lock().unwrap().events.clone()
    }

    pub fn attempts(&self, call: &Call) -> usize {
        self.events()
            .iter()
            .filter(|event| matches!(event, Event::Attempt(actual) if actual == call))
            .count()
    }

    pub fn proofs(&self, node: NodeId) -> usize {
        self.events()
            .iter()
            .filter(|event| matches!(event, Event::Proven(actual, _) if *actual == node))
            .count()
    }

    pub fn nodes(&self) -> HashMap<NodeId, Node> {
        self.0.lock().unwrap().nodes.clone()
    }

    pub fn buffers(&self) -> HashMap<BufferId, Vec<f32>> {
        self.0.lock().unwrap().buffers.clone()
    }

    pub fn fill(&self, id: BufferId, value: f32) {
        self.0
            .lock()
            .unwrap()
            .buffers
            .get_mut(&id)
            .unwrap()
            .fill(value);
    }

    fn insert(
        &self,
        node: NodeId,
        target: NodeId,
        def: Option<String>,
        params: ParamMap,
        onset: Option<Instant>,
    ) {
        let mut state = self.0.lock().unwrap();
        assert!(
            !state.nodes.contains_key(&node),
            "attempted to reuse live backend node {node:?}"
        );
        let generation = state.generations.entry(node).or_default();
        *generation += 1;
        let record = Node {
            generation: *generation,
            target,
            def,
            params,
            maps: HashMap::new(),
            onset,
        };
        state.nodes.insert(node, record.clone());
        state.events.push(Event::Created(node, record));
    }

    async fn gate(&self, node: NodeId, at: Option<Instant>) -> Result<(), std::io::Error> {
        self.attempt(Call::Gate(node)).await?;
        let mut state = self.0.lock().unwrap();
        state
            .nodes
            .get_mut(&node)
            .expect("gate addresses live allocation")
            .params
            .insert("gate".into(), 0.0);
        state
            .events
            .push(Event::GateCompleted(node, at, Instant::now()));
        Ok(())
    }
}

#[async_trait]
impl Backend for RecordedBackend {
    type Error = std::io::Error;

    async fn load_synthdef(&self, name: &str, _: &[u8]) -> Result<(), Self::Error> {
        self.attempt(Call::LoadSynth(name.into())).await
    }

    async fn create_synth(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        _: AddAction,
        params: &ParamMap,
    ) -> Result<(), Self::Error> {
        self.insert(node, target, Some(def.into()), params.clone(), None);
        self.attempt(Call::CreateSynth(def.into())).await?;
        Ok(())
    }

    async fn create_synth_at(
        &self,
        def: &str,
        node: NodeId,
        target: NodeId,
        _: AddAction,
        params: &ParamMap,
        buses: &[(String, u32)],
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        self.insert(node, target, Some(def.into()), params.clone(), at);
        self.attempt(Call::CreateSynth(def.into())).await?;
        for (param, bus) in buses {
            self.map_param_to_bus(node, param, *bus).await?;
        }
        Ok(())
    }

    async fn create_group(
        &self,
        node: NodeId,
        target: NodeId,
        _: AddAction,
    ) -> Result<(), Self::Error> {
        self.insert(node, target, None, ParamMap::new(), None);
        self.attempt(Call::CreateGroup).await?;
        Ok(())
    }

    async fn free_node(&self, node: NodeId) -> Result<(), Self::Error> {
        self.attempt(Call::Free(node)).await?;
        let mut state = self.0.lock().unwrap();
        let generation = *state
            .generations
            .get(&node)
            .expect("free addresses a submitted allocation");
        // This model completes destruction at the following proof operation.
        // A successful submission alone leaves the graph and ownership intact.
        if !state.pending_frees.contains(&(node, generation)) {
            state.pending_frees.push((node, generation));
        }
        Ok(())
    }

    async fn sync(&self) -> Result<(), Self::Error> {
        self.attempt(Call::Sync).await?;
        let pending = self.0.lock().unwrap().pending_frees.clone();
        for (node, generation) in pending {
            self.attempt(Call::Proof(node)).await?;
            let mut state = self.0.lock().unwrap();
            if state.generations.get(&node) == Some(&generation) {
                state.nodes.remove(&node);
                if state.ended.insert((node, generation)) {
                    state.events.push(Event::Proven(node, generation));
                }
            }
            state
                .pending_frees
                .retain(|allocation| *allocation != (node, generation));
        }
        Ok(())
    }

    fn node_has_ended(&self, node: NodeId) -> bool {
        let state = self.0.lock().unwrap();
        state
            .generations
            .get(&node)
            .is_some_and(|generation| state.ended.contains(&(node, *generation)))
    }

    async fn run_node(&self, _: NodeId, _: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn set_param(&self, node: NodeId, param: &str, value: f32) -> Result<(), Self::Error> {
        if param == "gate" && value == 0.0 {
            return self.gate(node, None).await;
        }
        let mut state = self.0.lock().unwrap();
        state
            .nodes
            .get_mut(&node)
            .expect("set addresses live allocation")
            .params
            .insert(param.into(), value);
        state.events.push(Event::Set(node, param.into(), value));
        Ok(())
    }

    async fn set_param_at(
        &self,
        node: NodeId,
        param: &str,
        value: f32,
        at: Option<Instant>,
    ) -> Result<(), Self::Error> {
        if param == "gate" && value == 0.0 {
            self.gate(node, at).await
        } else {
            self.set_param(node, param, value).await
        }
    }

    async fn map_param_to_bus(
        &self,
        node: NodeId,
        param: &str,
        bus: u32,
    ) -> Result<(), Self::Error> {
        self.attempt(Call::Map(param.into())).await?;
        let mut state = self.0.lock().unwrap();
        state
            .nodes
            .get_mut(&node)
            .expect("map addresses live allocation")
            .maps
            .insert(param.into(), bus);
        state.events.push(Event::Mapped(node, param.into(), bus));
        Ok(())
    }

    async fn load_buffer(&self, id: BufferId, path: &Path) -> Result<BufferInfo, Self::Error> {
        let path = path.to_string_lossy().into_owned();
        // Model a submitted allocation whose eventual response can time out.
        self.0.lock().unwrap().buffers.insert(id, vec![0.0; 16]);
        self.0
            .lock()
            .unwrap()
            .events
            .push(Event::BufferLoaded(id, path.clone()));
        self.attempt(Call::LoadBuffer(path)).await?;
        Ok(BufferInfo {
            frames: 16,
            channels: 1,
            sample_rate: 48000.0,
        })
    }

    async fn alloc_buffer(
        &self,
        id: BufferId,
        frames: u32,
        channels: u16,
    ) -> Result<BufferInfo, Self::Error> {
        self.0
            .lock()
            .unwrap()
            .buffers
            .insert(id, vec![0.0; frames as usize * channels as usize]);
        self.attempt(Call::AllocBuffer(id)).await?;
        Ok(BufferInfo {
            frames,
            channels,
            sample_rate: 48000.0,
        })
    }

    async fn write_buffer(&self, _: BufferId, _: &Path) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn free_buffer(&self, id: BufferId) -> Result<(), Self::Error> {
        self.attempt(Call::FreeBuffer(id)).await?;
        let mut state = self.0.lock().unwrap();
        state.buffers.remove(&id);
        state.events.push(Event::BufferFreed(id));
        Ok(())
    }

    fn current_time(&self) -> Instant {
        Instant::now()
    }
}
