//! Backend-neutral precise liveness for GC-managed values in verified Core IR.

use anyhow::{Result, bail};
use ogma_core_ir::{
    BasicBlock, BlockParameter, ExceptionFlow, FunctionDocument, Representation, Terminator,
    verify_document,
};
use ogma_runtime::{MAX_NATIVE_ROOT_MAP_ENTRIES, MAX_NATIVE_ROOT_SLOTS, MAX_NATIVE_SAFEPOINTS};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};

/// Stable identity of a native frame's function descriptor.
pub fn stable_function_id(function_id: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in function_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash.max(1)
}

/// Whether a Core IR representation can contain a GC-managed JavaScript value.
#[must_use]
pub fn is_gc_managed_representation(representation: Representation) -> bool {
    matches!(
        representation,
        Representation::Boxed
            | Representation::StringRef
            | Representation::SymbolRef
            | Representation::BigintRef
            | Representation::ObjectRef
            | Representation::ArrayRef
            | Representation::FunctionRef
            | Representation::ExceptionRef
    )
}

/// Stable assignment from a Core IR SSA value to one native shadow-root slot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct NativeGcRootValue {
    /// Original Core IR value identity.
    pub value_id: String,
    /// Fixed zero-based slot within this function's native frame.
    pub slot: u32,
}

/// SSA root move required on one CFG edge to materialize destination block parameters.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct NativeGcRootTransfer {
    /// Root value available at the predecessor edge.
    pub source_value_id: String,
    /// Destination block parameter receiving the root.
    pub destination_value_id: String,
    /// Source slot live on the predecessor edge.
    pub source_slot: u32,
    /// Destination slot reserved for the destination block parameter.
    pub destination_slot: u32,
}

/// Position at which a native frame must publish a new exact root map.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeGcSafepointKind {
    /// Before the first native instruction, after function arguments are materialized.
    FunctionEntry,
    /// At entry to a non-entry CFG block, after edge arguments become block parameters.
    BlockEntry,
    /// Immediately before a Core IR instruction with a GC-capable effect.
    InstructionBefore,
    /// Immediately after a GC-capable instruction has materialized its result.
    InstructionAfter,
    /// On a normal control-flow edge before transferring destination block parameters.
    ControlFlowEdge,
    /// At a normal function return, before transferring the result to the caller.
    FunctionReturn,
    /// After the result has been transferred to a callback or host root, before frame teardown.
    FrameCleanup,
}

/// Exact live-reference set at one native safepoint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct NativeGcSafepoint {
    /// Unique function-local safepoint identity.
    pub id: u32,
    /// Position in the native control-flow graph.
    pub kind: NativeGcSafepointKind,
    /// Core IR basic block containing this safepoint, when applicable.
    pub block_id: Option<String>,
    /// Core IR instruction causing the safepoint, when applicable.
    pub instruction_id: Option<String>,
    /// Normal CFG edge destination for ControlFlowEdge maps.
    pub edge_target: Option<String>,
    /// Local exception-handler destination for an instruction's exceptional edge.
    pub exception_target: Option<String>,
    /// Sorted live SSA value identities represented by the map.
    pub live_values: Vec<String>,
    /// Sorted unique root-slot indexes corresponding to live_values.
    pub live_slots: Vec<u32>,
    /// Explicit SSA root moves needed to materialize target block parameters on this normal edge.
    pub edge_transfers: Vec<NativeGcRootTransfer>,
    /// Explicit SSA root moves needed by the exceptional successor of an instruction.
    /// The Runtime completion handoff applies these moves when control enters the handler.
    pub exception_transfers: Vec<NativeGcRootTransfer>,
    /// True when this safepoint's exceptional successor requires an explicit Runtime handoff.
    /// This also covers implicit GC-managed exception values with no explicit block parameter.
    /// Native exception/completion routing is owned by OGM-66.
    pub requires_exception_handoff: bool,
    /// True when this safepoint is on a suspension-capable operation.
    /// Native frames cannot remain active across suspension without continuation roots.
    pub requires_continuation_transfer: bool,
}

/// Validated precise root-map plan derived from one verified Core IR function.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct NativeGcFramePlan {
    /// Stable non-zero function identity.
    pub function_id: u64,
    /// Original Core IR function identity.
    pub source_function_id: String,
    /// Fixed number of root slots reserved by the native activation.
    pub root_slot_count: u32,
    /// Stable SSA-value-to-slot assignment.
    pub roots: Vec<NativeGcRootValue>,
    /// All entry, block, effect, return and teardown maps in emission order.
    pub safepoints: Vec<NativeGcSafepoint>,
}

impl NativeGcFramePlan {
    /// Validate the plan's slot assignment, map identity, ordering and bounds.
    pub fn validate(&self) -> Result<()> {
        if self.function_id == 0 || self.source_function_id.is_empty() {
            bail!("native GC plan requires stable non-empty function identity");
        }
        if self.root_slot_count as usize > MAX_NATIVE_ROOT_SLOTS
            || self.safepoints.len() > MAX_NATIVE_SAFEPOINTS
        {
            bail!("native GC frame exceeds Runtime root-map bounds");
        }
        if self.roots.len() != self.root_slot_count as usize {
            bail!(
                "native GC plan root count mismatch: slots={} roots={}",
                self.root_slot_count,
                self.roots.len()
            );
        }
        let mut root_ids = HashSet::with_capacity(self.roots.len());
        for (expected_slot, root) in self.roots.iter().enumerate() {
            if root.value_id.is_empty()
                || root.slot as usize != expected_slot
                || !root_ids.insert(root.value_id.as_str())
            {
                bail!("native GC plan contains duplicate or unstable root slot assignments");
            }
        }
        if self.safepoints.is_empty() {
            bail!("native GC plan must contain at least a function-entry map");
        }
        let mut ids = HashSet::with_capacity(self.safepoints.len());
        let mut total_live_slots = 0_usize;
        for map in &self.safepoints {
            total_live_slots = total_live_slots
                .checked_add(map.live_slots.len())
                .ok_or_else(|| anyhow::anyhow!("native GC root-map entry count overflow"))?;
            if total_live_slots > MAX_NATIVE_ROOT_MAP_ENTRIES {
                bail!("native GC plan exceeds Runtime root-map entry limit");
            }
            if !ids.insert(map.id)
                || (map.kind == NativeGcSafepointKind::ControlFlowEdge && map.edge_target.is_none())
                || map.live_values.iter().collect::<HashSet<_>>().len() != map.live_values.len()
                || map.live_values.len() != map.live_slots.len()
                || map
                    .live_slots
                    .iter()
                    .any(|slot| *slot >= self.root_slot_count)
                || map.live_slots.windows(2).any(|pair| pair[0] >= pair[1])
            {
                bail!(
                    "native GC plan contains an invalid safepoint map {}",
                    map.id
                );
            }
            for (value_id, slot) in map.live_values.iter().zip(&map.live_slots) {
                let root = self
                    .roots
                    .get(*slot as usize)
                    .ok_or_else(|| anyhow::anyhow!("native GC slot {slot} is out of bounds"))?;
                if root.value_id != *value_id {
                    bail!(
                        "native GC safepoint {} maps {} to slot {}, but slot belongs to {}",
                        map.id,
                        value_id,
                        slot,
                        root.value_id
                    );
                }
            }
            if map.kind != NativeGcSafepointKind::ControlFlowEdge
                && !map.edge_transfers.is_empty()
            {
                bail!("native GC edge transfers are only valid on ControlFlowEdge maps");
            }
            if map.kind != NativeGcSafepointKind::InstructionBefore
                && (map.exception_target.is_some() || !map.exception_transfers.is_empty())
            {
                bail!("native GC exception targets and transfers are only valid on InstructionBefore maps");
            }
            if !map.exception_transfers.is_empty()
                && (!map.requires_exception_handoff || map.exception_target.is_none())
            {
                bail!("native GC exception transfers require a targeted Runtime handoff");
            }
            let mut transfer_destinations = HashSet::new();
            for transfer in map.edge_transfers.iter().chain(&map.exception_transfers) {
                let source = self
                    .roots
                    .get(transfer.source_slot as usize)
                    .ok_or_else(|| anyhow::anyhow!("native GC source slot {} is out of bounds", transfer.source_slot))?;
                let destination = self
                    .roots
                    .get(transfer.destination_slot as usize)
                    .ok_or_else(|| anyhow::anyhow!("native GC destination slot {} is out of bounds", transfer.destination_slot))?;
                if source.value_id != transfer.source_value_id
                    || destination.value_id != transfer.destination_value_id
                    || !map.live_values.contains(&transfer.source_value_id)
                    || transfer.source_slot == transfer.destination_slot
                    || !transfer_destinations.insert(transfer.destination_value_id.as_str())
                {
                    bail!("native GC safepoint {} contains an invalid root transfer", map.id);
                }
            }
        }
        Ok(())
    }

    /// Retrieve a safepoint by stable function-local identity.
    #[must_use]
    pub fn safepoint(&self, id: u32) -> Option<&NativeGcSafepoint> {
        self.safepoints.iter().find(|map| map.id == id)
    }

    /// Find the map produced for a specific instruction boundary.
    #[must_use]
    pub fn instruction_safepoint(
        &self,
        instruction_id: &str,
        kind: NativeGcSafepointKind,
    ) -> Option<&NativeGcSafepoint> {
        self.safepoints
            .iter()
            .find(|map| map.instruction_id.as_deref() == Some(instruction_id) && map.kind == kind)
    }
}

#[derive(Default)]
struct BlockLiveness {
    uses: BTreeSet<String>,
    definitions: HashSet<String>,
    live_in: BTreeSet<String>,
    live_out: BTreeSet<String>,
}

struct RawSafepoint {
    id: u32,
    kind: NativeGcSafepointKind,
    block_id: Option<String>,
    instruction_id: Option<String>,
    edge_target: Option<String>,
    exception_target: Option<String>,
    live_values: BTreeSet<String>,
    edge_transfers: Vec<PendingRootTransfer>,
    exception_transfers: Vec<PendingRootTransfer>,
    requires_exception_handoff: bool,
    requires_continuation_transfer: bool,
}

fn is_gc_value(document: &FunctionDocument, value_id: &str) -> bool {
    let function = &document.function;
    if function.parameters.iter().any(|parameter| {
        parameter.id == value_id && is_gc_managed_representation(parameter.representation)
    }) {
        return true;
    }
    for block in &function.blocks {
        for parameter in &block.parameters {
            if let BlockParameter::Value(value) = parameter
                && value.id == value_id
                && is_gc_managed_representation(value.representation)
            {
                return true;
            }
        }
        if block.exception_parameter.as_ref().is_some_and(|value| {
            value.id == value_id && is_gc_managed_representation(value.representation)
        }) {
            return true;
        }
        if block.instructions.iter().any(|instruction| {
            instruction.result.as_ref().is_some_and(|value| {
                value.id == value_id && is_gc_managed_representation(value.representation)
            })
        }) {
            return true;
        }
    }
    false
}

fn add_gc_value(document: &FunctionDocument, set: &mut BTreeSet<String>, value: &str) {
    if is_gc_value(document, value) {
        set.insert(value.to_owned());
    }
}

fn edge_live_values(
    document: &FunctionDocument,
    target: &BasicBlock,
    arguments: &[String],
    target_live_in: &BTreeSet<String>,
) -> Result<(BTreeSet<String>, bool, Vec<PendingRootTransfer>)> {
    if arguments.len() != target.parameters.len() {
        bail!(
            "Core IR edge to {} has {} arguments for {} parameters",
            target.id,
            arguments.len(),
            target.parameters.len()
        );
    }
    let mut live = BTreeSet::new();
    let mut mapped_parameters = HashSet::new();
    let mut transfers = Vec::new();
    let mut requires_exception_handoff = false;
    for (parameter, argument) in target.parameters.iter().zip(arguments) {
        match parameter {
            BlockParameter::Value(value) => {
                mapped_parameters.insert(value.id.clone());
                if target_live_in.contains(&value.id)
                    && is_gc_managed_representation(value.representation)
                    && is_gc_value(document, argument)
                {
                    live.insert(argument.clone());
                    // An identity edge already has the destination SSA value in
                    // the same slot; materializing a self-transfer is unnecessary.
                    if argument != &value.id {
                        transfers.push(PendingRootTransfer {
                            source_value_id: argument.clone(),
                            destination_value_id: value.id.clone(),
                        });
                    }
                }
            }
            BlockParameter::Effect(effect) => {
                mapped_parameters.insert(effect.id.clone());
            }
        }
    }
    if let Some(exception_parameter) = &target.exception_parameter
        && target_live_in.contains(&exception_parameter.id)
    {
        requires_exception_handoff =
            is_gc_managed_representation(exception_parameter.representation);
    }
    for value in target_live_in {
        if mapped_parameters.contains(value)
            || target
                .exception_parameter
                .as_ref()
                .is_some_and(|exception| exception.id == *value)
        {
            continue;
        }
        add_gc_value(document, &mut live, value);
    }
    transfers.sort_by(|left, right| {
        left.destination_value_id.cmp(&right.destination_value_id)
    });
    Ok((live, requires_exception_handoff, transfers))
}

fn normal_edges(block: &BasicBlock) -> Vec<(String, Vec<String>)> {
    match &block.terminator {
        Terminator::Jump {
            target, arguments, ..
        } => vec![(target.clone(), arguments.clone())],
        Terminator::Branch {
            then_edge,
            else_edge,
            ..
        } => vec![
            (then_edge.target.clone(), then_edge.arguments.clone()),
            (else_edge.target.clone(), else_edge.arguments.clone()),
        ],
        Terminator::Return { .. } | Terminator::Unreachable { .. } => Vec::new(),
    }
}

fn instruction_exception_edge(
    instruction: &ogma_core_ir::Instruction,
) -> Option<(String, Vec<String>)> {
    match instruction.exception.as_ref()? {
        ExceptionFlow::Propagate => None,
        ExceptionFlow::Edge { target, arguments } => Some((target.clone(), arguments.clone())),
    }
}

fn needs_safepoint(effects: ogma_core_ir::Effects) -> bool {
    effects.may_gc
        || effects.may_allocate
        || effects.may_throw
        || effects.may_call_host
        || effects.may_reenter
        || effects.may_suspend
}

#[derive(Clone, Debug)]
struct PendingRootTransfer {
    source_value_id: String,
    destination_value_id: String,
}

struct PendingSafepoint {
    order: u64,
    kind: NativeGcSafepointKind,
    block_id: Option<String>,
    instruction_id: Option<String>,
    edge_target: Option<String>,
    exception_target: Option<String>,
    live_values: BTreeSet<String>,
    edge_transfers: Vec<PendingRootTransfer>,
    exception_transfers: Vec<PendingRootTransfer>,
    requires_exception_handoff: bool,
    requires_continuation_transfer: bool,
}

fn pending_map(maps: &mut Vec<PendingSafepoint>, map: PendingSafepoint) {
    maps.push(map);
}

fn resolve_root_transfers(
    transfers: Vec<PendingRootTransfer>,
    slots_by_value: &HashMap<&str, u32>,
) -> Result<Vec<NativeGcRootTransfer>> {
    transfers
        .into_iter()
        .map(|transfer| {
            let source_slot = slots_by_value
                .get(transfer.source_value_id.as_str())
                .copied()
                .ok_or_else(|| anyhow::anyhow!("no native slot for root-transfer source {}", transfer.source_value_id))?;
            let destination_slot = slots_by_value
                .get(transfer.destination_value_id.as_str())
                .copied()
                .ok_or_else(|| anyhow::anyhow!("no native slot for root-transfer destination {}", transfer.destination_value_id))?;
            Ok(NativeGcRootTransfer {
                source_value_id: transfer.source_value_id,
                destination_value_id: transfer.destination_value_id,
                source_slot,
                destination_slot,
            })
        })
        .collect()
}

/// Compute precise GC liveness from verified SSA definitions, operands, normal CFG edges,
/// block-parameter transfers and exceptional-handler edges.
///
/// This analysis is backend-neutral and intentionally does not decide whether the current
/// native lowering supports every operation. A backend that cannot materialize one of the
/// maps must reject native lowering rather than silently omit a managed reference.
pub fn analyze_native_gc_liveness(document: &FunctionDocument) -> Result<NativeGcFramePlan> {
    let diagnostics = verify_document(document);
    if !diagnostics.is_empty() {
        bail!("cannot derive native GC roots from unverified Core IR: {diagnostics:?}");
    }
    let function = &document.function;
    let blocks_by_id = function
        .blocks
        .iter()
        .map(|block| (block.id.as_str(), block))
        .collect::<HashMap<_, _>>();
    let mut liveness = function
        .blocks
        .iter()
        .map(|block| (block.id.clone(), BlockLiveness::default()))
        .collect::<HashMap<_, _>>();

    // Block parameters are deliberately not killed: their identities are live at block
    // entry and are substituted by predecessor edge arguments.
    for block in &function.blocks {
        let state = liveness
            .get_mut(&block.id)
            .ok_or_else(|| anyhow::anyhow!("missing liveness state for block {}", block.id))?;
        for instruction in &block.instructions {
            for operand in &instruction.operands {
                if !state.definitions.contains(operand) {
                    add_gc_value(document, &mut state.uses, operand);
                }
            }
            if let Some(result) = &instruction.result
                && is_gc_managed_representation(result.representation)
            {
                state.definitions.insert(result.id.clone());
            }
        }
        match &block.terminator {
            Terminator::Return {
                value: Some(value), ..
            } => {
                if !state.definitions.contains(value) {
                    add_gc_value(document, &mut state.uses, value);
                }
            }
            Terminator::Branch { condition, .. } => {
                if !state.definitions.contains(condition) {
                    add_gc_value(document, &mut state.uses, condition);
                }
            }
            Terminator::Jump { .. }
            | Terminator::Return { value: None, .. }
            | Terminator::Unreachable { .. } => {}
        }
    }

    // Backward fixed-point over the normal CFG and exceptional successors.
    // Exceptional edge operands must reach the throwing block's live_in so its
    // normal predecessor transfers them before native execution enters that block.
    // Values defined earlier in the same block are deliberately kept local: the
    // instruction-level reverse pass propagates their operands to the actual throw.
    let mut changed = true;
    while changed {
        changed = false;
        for block in function.blocks.iter().rev() {
            let mut next_out = BTreeSet::new();
            for (target_id, arguments) in normal_edges(block) {
                let target = blocks_by_id
                    .get(target_id.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing CFG target block {target_id}"))?;
                let target_live = &liveness
                    .get(target_id.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing liveness target {target_id}"))?
                    .live_in;
                let (edge_live, _, _) =
                    edge_live_values(document, target, &arguments, target_live)?;
                next_out.extend(edge_live);
            }

            let mut exceptional_in = BTreeSet::new();
            for (instruction_index, instruction) in block.instructions.iter().enumerate() {
                let Some((target_id, arguments)) = instruction_exception_edge(instruction) else {
                    continue;
                };
                let target = blocks_by_id
                    .get(target_id.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing exception target block {target_id}"))?;
                let target_live = &liveness
                    .get(target_id.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing exception liveness {target_id}"))?
                    .live_in;
                let (edge_live, _, _) =
                    edge_live_values(document, target, &arguments, target_live)?;
                let locally_defined_before_throw = block.instructions[..instruction_index]
                    .iter()
                    .filter_map(|prior| prior.result.as_ref())
                    .map(|result| result.id.as_str())
                    .collect::<HashSet<_>>();
                exceptional_in.extend(
                    edge_live
                        .into_iter()
                        .filter(|value| !locally_defined_before_throw.contains(value.as_str())),
                );
            }

            let state = liveness
                .get(&block.id)
                .ok_or_else(|| anyhow::anyhow!("missing liveness state for block {}", block.id))?;
            let mut next_in = state.uses.clone();
            next_in.extend(exceptional_in);
            next_in.extend(
                next_out
                    .iter()
                    .filter(|value| !state.definitions.contains(*value))
                    .cloned(),
            );
            let state = liveness
                .get_mut(&block.id)
                .ok_or_else(|| anyhow::anyhow!("missing liveness state for block {}", block.id))?;
            if next_out != state.live_out || next_in != state.live_in {
                state.live_out = next_out;
                state.live_in = next_in;
                changed = true;
            }
        }
    }

    let mut pending = Vec::<PendingSafepoint>::new();
    for block in &function.blocks {
        let state = liveness
            .get(&block.id)
            .ok_or_else(|| anyhow::anyhow!("missing block liveness {}", block.id))?;
        let mut terminator_live = state.live_out.clone();
        match &block.terminator {
            Terminator::Return {
                value: Some(value), ..
            } => {
                add_gc_value(document, &mut terminator_live, value);
            }
            Terminator::Branch { condition, .. } => {
                add_gc_value(document, &mut terminator_live, condition);
            }
            Terminator::Jump { .. }
            | Terminator::Return { value: None, .. }
            | Terminator::Unreachable { .. } => {}
        }

        // Every control-flow edge gets its own map: destination block parameters are
        // substituted back to the predecessor SSA values in this edge's argument list.
        for (edge_index, (target_id, arguments)) in normal_edges(block).into_iter().enumerate() {
            let target = blocks_by_id
                .get(target_id.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing CFG target block {target_id}"))?;
            let target_live = &liveness
                .get(target_id.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing liveness target {target_id}"))?
                .live_in;
            let (edge_live, _, edge_transfers) =
                edge_live_values(document, target, &arguments, target_live)?;
            pending_map(
                &mut pending,
                PendingSafepoint {
                    order: (block.instructions.len() as u64) * 4 + 3 + edge_index as u64,
                    kind: NativeGcSafepointKind::ControlFlowEdge,
                    block_id: Some(block.id.clone()),
                    instruction_id: None,
                    edge_target: Some(target_id),
                    exception_target: None,
                    live_values: edge_live,
                    edge_transfers,
                    exception_transfers: Vec::new(),
                    requires_exception_handoff: false,
                    requires_continuation_transfer: false,
                },
            );
        }

        if matches!(block.terminator, Terminator::Return { .. }) {
            pending_map(
                &mut pending,
                PendingSafepoint {
                    order: (block.instructions.len() as u64) * 4 + 3,
                    kind: NativeGcSafepointKind::FunctionReturn,
                    block_id: Some(block.id.clone()),
                    instruction_id: None,
                    edge_target: None,
                    exception_target: None,
                    live_values: terminator_live.clone(),
                    edge_transfers: Vec::new(),
                    exception_transfers: Vec::new(),
                    requires_exception_handoff: false,
                    requires_continuation_transfer: false,
                },
            );
        }

        let mut current = terminator_live;
        let mut instruction_maps = Vec::<PendingSafepoint>::new();
        for (reverse_index, instruction) in block.instructions.iter().rev().enumerate() {
            let instruction_index = block.instructions.len() - reverse_index - 1;
            let after = current.clone();
            let mut before = after.clone();
            if let Some(result) = &instruction.result {
                before.remove(&result.id);
            }
            for operand in &instruction.operands {
                add_gc_value(document, &mut before, operand);
            }
            // A propagated Runtime-helper failure is carried by the ABI status
            // channel, not by a managed exception object. js.throw is different:
            // its explicit operand is the completion payload and must remain rooted
            // until the caller/handler consumes or rethrows it.
            let mut exception_handoff = matches!(
                instruction.exception.as_ref(),
                Some(ExceptionFlow::Propagate)
            ) && instruction.op == "js.throw"
                && instruction
                    .operands
                    .first()
                    .is_some_and(|value| is_gc_value(document, value));
            let mut exception_target = None;
            let mut exception_transfers = Vec::new();
            if let Some((target_id, arguments)) = instruction_exception_edge(instruction) {
                exception_target = Some(target_id.clone());
                let target = blocks_by_id
                    .get(target_id.as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing exception target {target_id}"))?;
                let target_live = &liveness
                    .get(&target_id)
                    .ok_or_else(|| anyhow::anyhow!("missing exception liveness {target_id}"))?
                    .live_in;
                let (edge_live, edge_exception, edge_transfers) =
                    edge_live_values(document, target, &arguments, target_live)?;
                before.extend(edge_live);
                // Preserve exact source-to-handler root moves for OGM-66's completion handoff.
                // An implicit GC-managed exception still requires a handoff when no explicit
                // block-parameter transfer exists.
                exception_handoff = edge_exception || !edge_transfers.is_empty();
                exception_transfers = edge_transfers;
            }

            if needs_safepoint(instruction.effects) {
                pending_map(
                    &mut instruction_maps,
                    PendingSafepoint {
                        order: (instruction_index as u64) * 4 + 1,
                        kind: NativeGcSafepointKind::InstructionBefore,
                        block_id: Some(block.id.clone()),
                        instruction_id: Some(instruction.id.clone()),
                        edge_target: None,
                        exception_target,
                        live_values: before.clone(),
                        edge_transfers: Vec::new(),
                        exception_transfers,
                        requires_exception_handoff: exception_handoff,
                        requires_continuation_transfer: instruction.effects.may_suspend,
                    },
                );
            }
            if instruction.result.as_ref().is_some_and(|result| {
                after.contains(&result.id) && is_gc_managed_representation(result.representation)
            }) {
                pending_map(
                    &mut instruction_maps,
                    PendingSafepoint {
                        order: (instruction_index as u64) * 4 + 2,
                        kind: NativeGcSafepointKind::InstructionAfter,
                        block_id: Some(block.id.clone()),
                        instruction_id: Some(instruction.id.clone()),
                        edge_target: None,
                        exception_target: None,
                        live_values: after,
                        edge_transfers: Vec::new(),
                        exception_transfers: Vec::new(),
                        requires_exception_handoff: false,
                        requires_continuation_transfer: instruction.effects.may_suspend,
                    },
                );
            }
            current = before;
        }
        pending.extend(instruction_maps);

        let exception_live = block.exception_parameter.as_ref().is_some_and(|exception| {
            current.contains(&exception.id)
                && is_gc_managed_representation(exception.representation)
        });
        pending_map(
            &mut pending,
            PendingSafepoint {
                order: 0,
                kind: if block.id == function.entry_block {
                    NativeGcSafepointKind::FunctionEntry
                } else {
                    NativeGcSafepointKind::BlockEntry
                },
                block_id: Some(block.id.clone()),
                instruction_id: None,
                edge_target: None,
                exception_target: None,
                live_values: current,
                edge_transfers: Vec::new(),
                exception_transfers: Vec::new(),
                requires_exception_handoff: exception_live,
                requires_continuation_transfer: false,
            },
        );
    }

    // Stable ordering is block order, then the exact instruction boundary within each block.
    // A final empty map is published after the result has been transferred into a caller root.
    pending.sort_by(|left, right| {
        let left_block = left.block_id.as_deref().unwrap_or("");
        let right_block = right.block_id.as_deref().unwrap_or("");
        left_block
            .cmp(right_block)
            .then_with(|| left.order.cmp(&right.order))
            .then_with(|| left.edge_target.cmp(&right.edge_target))
    });
    let mut next_id = 0_u32;
    let mut raw_maps = Vec::with_capacity(pending.len() + 1);
    for pending_map in pending {
        let id = next_id;
        next_id = next_id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("native GC safepoint ID overflow"))?;
        raw_maps.push(RawSafepoint {
            id,
            kind: pending_map.kind,
            block_id: pending_map.block_id,
            instruction_id: pending_map.instruction_id,
            edge_target: pending_map.edge_target,
            exception_target: pending_map.exception_target,
            live_values: pending_map.live_values,
            edge_transfers: pending_map.edge_transfers,
            exception_transfers: pending_map.exception_transfers,
            requires_exception_handoff: pending_map.requires_exception_handoff,
            requires_continuation_transfer: pending_map.requires_continuation_transfer,
        });
    }
    let cleanup_id = next_id;
    raw_maps.push(RawSafepoint {
        id: cleanup_id,
        kind: NativeGcSafepointKind::FrameCleanup,
        block_id: None,
        instruction_id: None,
        edge_target: None,
        exception_target: None,
        live_values: BTreeSet::new(),
        edge_transfers: Vec::new(),
        exception_transfers: Vec::new(),
        requires_exception_handoff: false,
        requires_continuation_transfer: false,
    });

    let all_live_values = raw_maps
        .iter()
        .flat_map(|map| map.live_values.iter().cloned())
        .collect::<BTreeSet<_>>();
    let root_count = u32::try_from(all_live_values.len())
        .map_err(|_| anyhow::anyhow!("native GC root-slot count exceeds u32"))?;
    let roots = all_live_values
        .into_iter()
        .enumerate()
        .map(|(slot, value_id)| NativeGcRootValue {
            value_id,
            slot: slot as u32,
        })
        .collect::<Vec<_>>();
    let slots_by_value = roots
        .iter()
        .map(|root| (root.value_id.as_str(), root.slot))
        .collect::<HashMap<_, _>>();
    let safepoints = raw_maps
        .into_iter()
        .map(|map| {
            let live_values = map.live_values.into_iter().collect::<Vec<_>>();
            let live_slots = live_values
                .iter()
                .map(|value| {
                    slots_by_value
                        .get(value.as_str())
                        .copied()
                        .ok_or_else(|| anyhow::anyhow!("no native slot for live value {value}"))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(NativeGcSafepoint {
                id: map.id,
                kind: map.kind,
                block_id: map.block_id,
                instruction_id: map.instruction_id,
                edge_target: map.edge_target,
                exception_target: map.exception_target,
                live_values,
                live_slots,
                edge_transfers: resolve_root_transfers(map.edge_transfers, &slots_by_value)?,
                exception_transfers: resolve_root_transfers(
                    map.exception_transfers,
                    &slots_by_value,
                )?,
                requires_exception_handoff: map.requires_exception_handoff,
                requires_continuation_transfer: map.requires_continuation_transfer,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let plan = NativeGcFramePlan {
        function_id: stable_function_id(&function.id),
        source_function_id: function.id.clone(),
        root_slot_count: root_count,
        roots,
        safepoints,
    };
    plan.validate()?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogma_core_ir::parse_and_verify;

    fn fixture(source: &str) -> FunctionDocument {
        parse_and_verify(source).expect("Core IR liveness fixture must verify")
    }

    #[test]
    fn gc_reference_copy_emits_entry_before_after_return_and_cleanup_maps() {
        let document = fixture(include_str!("../fixtures/ogm65-native-gc-copy.json"));
        let plan = analyze_native_gc_liveness(&document).unwrap();
        assert_eq!(plan.root_slot_count, 2);
        assert_eq!(
            plan.roots
                .iter()
                .map(|root| (root.value_id.as_str(), root.slot))
                .collect::<Vec<_>>(),
            vec![("arg", 0), ("copied", 1)]
        );
        assert_eq!(
            plan.safepoints
                .iter()
                .map(|map| (
                    map.id,
                    map.kind,
                    map.live_values.clone(),
                    map.live_slots.clone()
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    0,
                    NativeGcSafepointKind::FunctionEntry,
                    vec!["arg".to_owned()],
                    vec![0]
                ),
                (
                    1,
                    NativeGcSafepointKind::InstructionBefore,
                    vec!["arg".to_owned()],
                    vec![0]
                ),
                (
                    2,
                    NativeGcSafepointKind::InstructionAfter,
                    vec!["copied".to_owned()],
                    vec![1]
                ),
                (
                    3,
                    NativeGcSafepointKind::FunctionReturn,
                    vec!["copied".to_owned()],
                    vec![1]
                ),
                (4, NativeGcSafepointKind::FrameCleanup, vec![], vec![]),
            ]
        );
    }

    #[test]
    fn call_boundary_maps_only_references_live_across_each_effectful_call() {
        let document = fixture(include_str!(
            "../../../tests/core-ir/fixtures/positive-call-boundary.json"
        ));
        let plan = analyze_native_gc_liveness(&document).unwrap();
        let add = plan
            .instruction_safepoint(
                "add_string_dynamic",
                NativeGcSafepointKind::InstructionBefore,
            )
            .expect("add safepoint");
        assert_eq!(
            add.live_values,
            vec![
                "callee".to_owned(),
                "receiver".to_owned(),
                "text".to_owned()
            ]
        );
        let call = plan
            .instruction_safepoint("invoke_dynamic", NativeGcSafepointKind::InstructionBefore)
            .expect("call safepoint");
        assert_eq!(
            call.live_values,
            vec![
                "callee".to_owned(),
                "mixed_sum".to_owned(),
                "receiver".to_owned()
            ]
        );
        assert!(!call.live_values.contains(&"object_left".to_owned()));
        assert!(!call.live_values.contains(&"object_right".to_owned()));
    }

    #[test]
    fn gc_reference_liveness_tracks_phi_like_values_across_branch_and_join_edges() {
        let document = fixture(include_str!("../fixtures/ogm65-native-gc-join.json"));
        let plan = analyze_native_gc_liveness(&document).unwrap();
        plan.validate().unwrap();

        let root_slot = |value_id: &str| {
            plan.roots
                .iter()
                .find(|root| root.value_id == value_id)
                .unwrap_or_else(|| panic!("missing root slot for {value_id}"))
                .slot
        };
        assert_eq!(plan.root_slot_count, 4);
        assert_eq!(root_slot("arg"), 0);
        assert_ne!(root_slot("left_ref"), root_slot("merged_ref"));
        assert_ne!(root_slot("right_ref"), root_slot("merged_ref"));

        let edges = plan
            .safepoints
            .iter()
            .filter(|map| map.kind == NativeGcSafepointKind::ControlFlowEdge)
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 4);

        for (source, target, value) in [
            ("entry", "left", "arg"),
            ("entry", "right", "arg"),
            ("left", "join", "left_ref"),
            ("right", "join", "right_ref"),
        ] {
            let edge = edges
                .iter()
                .find(|map| {
                    map.block_id.as_deref() == Some(source)
                        && map.edge_target.as_deref() == Some(target)
                })
                .unwrap_or_else(|| panic!("missing GC map for {source} -> {target}"));
            assert_eq!(edge.live_values, vec![value.to_owned()]);
            assert_eq!(edge.live_slots, vec![root_slot(value)]);
            let transfer = edge
                .edge_transfers
                .first()
                .expect("live GC block parameter requires a slot transfer");
            assert_eq!(transfer.source_value_id, value);
            let target_parameter = match target {
                "left" => "left_ref",
                "right" => "right_ref",
                "join" => "merged_ref",
                _ => unreachable!(),
            };
            assert_eq!(transfer.destination_value_id, target_parameter);
            assert_eq!(transfer.source_slot, root_slot(value));
            assert_eq!(transfer.destination_slot, root_slot(target_parameter));
            assert_ne!(transfer.source_slot, transfer.destination_slot);
        }

        for (block, value) in [
            ("left", "left_ref"),
            ("right", "right_ref"),
            ("join", "merged_ref"),
        ] {
            let entry = plan
                .safepoints
                .iter()
                .find(|map| {
                    map.kind == NativeGcSafepointKind::BlockEntry
                        && map.block_id.as_deref() == Some(block)
                })
                .expect("block entry map");
            assert_eq!(entry.live_values, vec![value.to_owned()]);
        }
    }

    #[test]
    fn gc_reference_liveness_omits_identity_transfers_on_loop_back_edges() {
        let document = fixture(include_str!("../fixtures/ogm65-native-gc-loop.json"));
        let plan = analyze_native_gc_liveness(&document).unwrap();
        plan.validate().unwrap();

        let loop_edge = plan
            .safepoints
            .iter()
            .find(|map| {
                map.kind == NativeGcSafepointKind::ControlFlowEdge
                    && map.block_id.as_deref() == Some("loop")
                    && map.edge_target.as_deref() == Some("loop")
            })
            .expect("loop back-edge map");
        assert_eq!(loop_edge.live_values, vec!["loop_ref".to_owned()]);
        assert_eq!(loop_edge.live_slots.len(), 1);
        assert!(loop_edge.edge_transfers.is_empty());

        let entry_edge = plan
            .safepoints
            .iter()
            .find(|map| {
                map.kind == NativeGcSafepointKind::ControlFlowEdge
                    && map.block_id.as_deref() == Some("entry")
                    && map.edge_target.as_deref() == Some("loop")
            })
            .expect("entry-to-loop edge map");
        assert_eq!(entry_edge.live_values, vec!["arg".to_owned()]);
        assert_eq!(entry_edge.edge_transfers.len(), 1);
        assert_eq!(entry_edge.edge_transfers[0].destination_value_id, "loop_ref");
    }

    #[test]
    fn gc_reference_liveness_omits_identity_transfers_on_loop_back_edges() {
        let document = fixture(include_str!("../fixtures/ogm65-native-gc-loop.json"));
        let plan = analyze_native_gc_liveness(&document).unwrap();
        plan.validate().unwrap();

        let edge = |source: &str, target: &str| {
            plan.safepoints
                .iter()
                .find(|map| {
                    map.kind == NativeGcSafepointKind::ControlFlowEdge
                        && map.block_id.as_deref() == Some(source)
                        && map.edge_target.as_deref() == Some(target)
                })
                .unwrap_or_else(|| panic!("missing edge map {source} -> {target}"))
        };

        let entry_to_loop = edge("entry", "loop");
        assert_eq!(entry_to_loop.live_values, vec!["created".to_owned()]);
        assert_eq!(entry_to_loop.edge_transfers.len(), 1);
        assert_eq!(entry_to_loop.edge_transfers[0].destination_value_id, "loop_ref");

        let back_edge = edge("loop", "loop");
        assert_eq!(back_edge.live_values, vec!["loop_ref".to_owned()]);
        assert!(back_edge.edge_transfers.is_empty());

        let loop_to_exit = edge("loop", "exit");
        assert_eq!(loop_to_exit.live_values, vec!["loop_ref".to_owned()]);
        assert_eq!(loop_to_exit.edge_transfers.len(), 1);
        assert_eq!(loop_to_exit.edge_transfers[0].destination_value_id, "final_ref");
    }

    #[test]
    fn exceptional_edge_liveness_reaches_non_entry_predecessors() {
        let document = fixture(include_str!(
            "../fixtures/ogm65-native-gc-exception-predecessor.json"
        ));
        let plan = analyze_native_gc_liveness(&document).unwrap();
        plan.validate().unwrap();

        let slot = |value_id: &str| {
            plan.roots
                .iter()
                .find(|root| root.value_id == value_id)
                .unwrap_or_else(|| panic!("missing root slot for {value_id}"))
                .slot
        };
        let entry_edge = plan
            .safepoints
            .iter()
            .find(|map| {
                map.kind == NativeGcSafepointKind::ControlFlowEdge
                    && map.block_id.as_deref() == Some("entry")
                    && map.edge_target.as_deref() == Some("throwing")
            })
            .expect("entry -> throwing edge map");
        assert_eq!(entry_edge.live_values, vec!["arg".to_owned()]);
        assert_eq!(entry_edge.live_slots, vec![slot("arg")]);
        let entry_transfer = entry_edge
            .edge_transfers
            .first()
            .expect("predecessor must transfer the handler-live block parameter");
        assert_eq!(entry_transfer.source_value_id, "arg");
        assert_eq!(entry_transfer.destination_value_id, "throw_arg");

        let throwing_entry = plan
            .safepoints
            .iter()
            .find(|map| {
                map.kind == NativeGcSafepointKind::BlockEntry
                    && map.block_id.as_deref() == Some("throwing")
            })
            .expect("throwing block entry map");
        assert_eq!(throwing_entry.live_values, vec!["throw_arg".to_owned()]);
        assert!(
            !throwing_entry.live_values.contains(&"local_edge_value".to_owned()),
            "an SSA value defined inside the throwing block must not leak into its entry map"
        );

        let before = plan
            .instruction_safepoint("allocate", NativeGcSafepointKind::InstructionBefore)
            .expect("allocation before-map");
        assert_eq!(
            before.live_values,
            vec!["local_edge_value".to_owned(), "throw_arg".to_owned()]
        );
        assert!(before.requires_exception_handoff);
        assert_eq!(before.exception_target.as_deref(), Some("handler"));
        assert_eq!(before.exception_transfers.len(), 2);
        for (source, destination) in [
            ("throw_arg", "handler_arg"),
            ("local_edge_value", "handler_local"),
        ] {
            let transfer = before
                .exception_transfers
                .iter()
                .find(|transfer| transfer.destination_value_id == destination)
                .unwrap_or_else(|| panic!("missing exceptional root transfer to {destination}"));
            assert_eq!(transfer.source_value_id, source);
            assert_eq!(transfer.source_slot, slot(source));
            assert_eq!(transfer.destination_slot, slot(destination));
            assert_ne!(transfer.source_slot, transfer.destination_slot);
        }

        let handler_entry = plan
            .safepoints
            .iter()
            .find(|map| {
                map.kind == NativeGcSafepointKind::BlockEntry
                    && map.block_id.as_deref() == Some("handler")
            })
            .expect("exception handler block entry map");
        assert_eq!(
            handler_entry.live_values,
            vec!["handler_arg".to_owned(), "handler_local".to_owned()]
        );

        let after = plan
            .instruction_safepoint("allocate", NativeGcSafepointKind::InstructionAfter)
            .expect("allocation after-map");
        assert_eq!(after.live_values, vec!["created".to_owned()]);
    }

    #[test]
    fn exception_handler_reference_is_rooted_at_handler_safepoints() {
        let document = fixture(include_str!(
            "../../../tests/core-ir/fixtures/positive-dynamic-exception.json"
        ));
        let plan = analyze_native_gc_liveness(&document).unwrap();
        let rethrow = plan
            .instruction_safepoint("rethrow", NativeGcSafepointKind::InstructionBefore)
            .expect("rethrow safepoint");
        assert_eq!(rethrow.live_values, vec!["caught".to_owned()]);
        assert_eq!(rethrow.live_slots.len(), 1);
        assert!(rethrow.requires_exception_handoff);
        assert_eq!(rethrow.exception_target, None);

        let throwing_call = plan
            .instruction_safepoint("add", NativeGcSafepointKind::InstructionBefore)
            .expect("potentially throwing Runtime operation safepoint");
        assert!(
            throwing_call.requires_exception_handoff,
            "live implicit exception values must require the exception handoff protocol"
        );
        assert_eq!(throwing_call.exception_target.as_deref(), Some("handler"));
    }
}
