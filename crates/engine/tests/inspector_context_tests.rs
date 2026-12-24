// EDB - Ethereum Debugger
// Copyright (C) 2024 Zhuo Zhang and Wuqi Zhang
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! Checks that the inspectors work with context types other than [`EdbContext`].
//!
//! Each transaction runs once with [`EdbContext`] and once with [`WrapperContext`], a distinct
//! type standing in for the context of an EVM built on top of revm. Both runs must record the
//! same data, and that data must match values worked out by hand from the fixture contracts.

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use alloy_dyn_abi::{DynSolValue, JsonAbiExt};
use alloy_primitives::{Address, B256, Bytes, Log, TxKind, U256, address};
use delegate::delegate;
use edb_common::{
    EdbContext, relax_evm_constraints,
    types::{EdbSolValue, ExecutionFrameId, Trace},
};
use edb_engine::{
    Artifact, CallTracer, HookSnapshot, HookSnapshotInspector, HookSnapshots, OpcodeSnapshot,
    OpcodeSnapshotInspector, OpcodeSnapshots, TweakInspector,
    analysis::{AnalysisResult, analyze},
    find_or_install_solc, instrument_and_recompile_source_code,
};
use foundry_block_explorers::contract::{Metadata, SourceCodeMetadata};
use foundry_compilers::{
    Artifact as _,
    artifacts::{
        Contract, EvmVersion, Settings, SolcInput, Source, Sources,
        output_selection::OutputSelection,
    },
    solc::SolcLanguage,
};
use revm::{
    Database, InspectEvm, Inspector,
    bytecode::Bytecode,
    context::{
        BlockEnv, CfgEnv, Context, ContextSetters, ContextTr, Evm, Journal, LocalContext, TxEnv,
        result::ExecutionResult,
    },
    context_interface::{
        cfg::GasParams,
        context::{ContextError, SStoreResult, SelfDestructResult, StateLoad},
        host::{Host, LoadError},
        journaled_state::AccountInfoLoad,
    },
    database::{CacheDB, EmptyDB},
    handler::{EthPrecompiles, instructions::EthInstructions},
    primitives::hardfork::SpecId,
    state::AccountInfo,
};

type TestDB = CacheDB<EmptyDB>;

const SOLC_VERSION: &str = "0.8.30";
const SENDER: Address = address!("0x1000000000000000000000000000000000000001");
const PARENT: Address = address!("0x2000000000000000000000000000000000000002");
const CHILD: Address = address!("0x3000000000000000000000000000000000000003");

const SOURCE: &str = r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

contract Child {
    uint256 public stored;

    constructor(uint256 initial) {
        uint256 doubled = initial * 2;
        stored = doubled;
    }

    function write(uint256 amount) external returns (uint256) {
        uint256 increased = amount + 1;
        stored = increased;
        assembly { tstore(1, increased) }
        return increased;
    }

    function fail(uint256 amount) external {
        uint256 rejected = amount + 7;
        stored = rejected;
        assembly { tstore(2, rejected) }
        revert("rejected");
    }
}

contract Parent {
    uint256 public stored;

    function run(Child child, uint256 amount) external returns (bool) {
        uint256 called = child.write(amount);
        new Child(called);
        (bool delegated, ) = address(child).delegatecall(abi.encodeCall(Child.write, (called)));
        (bool failed, ) = address(child).call(abi.encodeCall(Child.fail, (amount)));
        return delegated && !failed;
    }
}
"#;

/// A context that owns an [`EdbContext`] but is a different type to the inspectors.
struct WrapperContext(EdbContext<TestDB>);

impl Host for WrapperContext {
    delegate! {
        to self.0 {
            fn basefee(&self) -> U256;
            fn blob_gasprice(&self) -> U256;
            fn gas_limit(&self) -> U256;
            fn difficulty(&self) -> U256;
            fn prevrandao(&self) -> Option<U256>;
            fn block_number(&self) -> U256;
            fn timestamp(&self) -> U256;
            fn beneficiary(&self) -> Address;
            fn slot_num(&self) -> U256;
            fn chain_id(&self) -> U256;
            fn effective_gas_price(&self) -> U256;
            fn caller(&self) -> Address;
            fn blob_hash(&self, number: usize) -> Option<U256>;
            fn max_initcode_size(&self) -> usize;
            fn gas_params(&self) -> &GasParams;
            fn is_amsterdam_eip8037_enabled(&self) -> bool;
            fn block_hash(&mut self, number: u64) -> Option<B256>;
            fn selfdestruct(
                &mut self,
                address: Address,
                target: Address,
                skip_cold_load: bool,
            ) -> Result<StateLoad<SelfDestructResult>, LoadError>;
            fn log(&mut self, log: Log);
            fn sstore_skip_cold_load(
                &mut self,
                address: Address,
                key: U256,
                value: U256,
                skip_cold_load: bool,
            ) -> Result<StateLoad<SStoreResult>, LoadError>;
            fn sload_skip_cold_load(
                &mut self,
                address: Address,
                key: U256,
                skip_cold_load: bool,
            ) -> Result<StateLoad<U256>, LoadError>;
            fn tstore(&mut self, address: Address, key: U256, value: U256);
            fn tload(&mut self, address: Address, key: U256) -> U256;
            fn load_account_info_skip_cold_load(
                &mut self,
                address: Address,
                load_code: bool,
                skip_cold_load: bool,
            ) -> Result<AccountInfoLoad<'_>, LoadError>;
        }
    }
}

impl ContextTr for WrapperContext {
    type Block = BlockEnv;
    type Tx = TxEnv;
    type Cfg = CfgEnv;
    type Db = CacheDB<TestDB>;
    type Journal = Journal<CacheDB<TestDB>>;
    type Chain = ();
    type Local = LocalContext;

    delegate! {
        to self.0 {
            fn all(
                &self,
            ) -> (&BlockEnv, &TxEnv, &CfgEnv, &Self::Db, &Self::Journal, &(), &LocalContext);
            fn all_mut(
                &mut self,
            ) -> (&BlockEnv, &TxEnv, &CfgEnv, &mut Self::Journal, &mut (), &mut LocalContext);
            fn error(&mut self) -> &mut Result<(), ContextError<<Self::Db as Database>::Error>>;
        }
    }
}

impl ContextSetters for WrapperContext {
    delegate! {
        to self.0 {
            fn set_tx(&mut self, tx: TxEnv);
            fn set_block(&mut self, block: BlockEnv);
        }
    }
}

/// Shorthand for the contexts used here.
trait TestContext:
    ContextSetters<Tx = TxEnv, Db = CacheDB<TestDB>, Journal = Journal<CacheDB<TestDB>>>
{
}

impl<CTX> TestContext for CTX where
    CTX: ContextSetters<Tx = TxEnv, Db = CacheDB<TestDB>, Journal = Journal<CacheDB<TestDB>>>
{
}

/// Execute `tx` in an EVM built around `ctx`.
fn inspect<CTX: TestContext>(ctx: CTX, tx: TxEnv, inspector: impl Inspector<CTX>) {
    // The inspectors may replace init code, but must not change where it is deployed.
    let created = tx.kind.is_create().then(|| SENDER.create(0));
    let result = Evm::new_with_inspector(
        ctx,
        inspector,
        EthInstructions::new_mainnet_with_spec(SpecId::CANCUN),
        EthPrecompiles::new(SpecId::CANCUN),
    )
    .inspect_one_tx(tx)
    .expect("transaction is valid");
    assert!(matches!(result, ExecutionResult::Success { .. }), "unexpected result: {result:?}");
    assert_eq!(result.created_address(), created);
}

fn record_trace<CTX: TestContext>(ctx: CTX, tx: TxEnv) -> Trace {
    let mut tracer = CallTracer::new();
    inspect(ctx, tx, &mut tracer);
    tracer.into_replay_result().execution_trace
}

fn record_opcodes<CTX: TestContext>(ctx: CTX, tx: TxEnv, trace: &Trace) -> OpcodeSnapshots<TestDB> {
    let mut inspector = OpcodeSnapshotInspector::new(&ctx, trace);
    inspect(ctx, tx, &mut inspector);
    inspector.into_snapshots()
}

fn record_hooks<CTX: TestContext>(
    ctx: CTX,
    tx: TxEnv,
    trace: &Trace,
    analysis: &HashMap<Address, AnalysisResult>,
    creation_hooks: Vec<(&Contract, &Contract, &Bytes)>,
) -> HookSnapshots<TestDB> {
    let mut inspector = HookSnapshotInspector::new(&ctx, trace, analysis);
    inspector.with_creation_hooks(creation_hooks).unwrap();
    inspect(ctx, tx, &mut inspector);
    inspector.into_snapshots()
}

/// The fixture contracts as written, their analysis, and their instrumented build.
struct Fixture {
    original: Artifact,
    instrumented: Artifact,
    analysis: AnalysisResult,
}

impl Fixture {
    fn new() -> Self {
        let mut settings = Settings::new(OutputSelection::complete_output_selection());
        settings.evm_version = Some(EvmVersion::Cancun);
        let sources = Sources::from_iter([(PathBuf::from("Fixture.sol"), Source::new(SOURCE))]);
        let input = SolcInput::new(SolcLanguage::Solidity, sources, settings);
        let output = find_or_install_solc(&SOLC_VERSION.parse().unwrap())
            .unwrap()
            .compile_exact(&input)
            .unwrap();
        assert!(!output.has_error(), "{:?}", output.errors);

        let meta = Metadata {
            source_code: SourceCodeMetadata::SourceCode(SOURCE.to_string()),
            abi: String::new(),
            contract_name: "Parent".to_string(),
            compiler_version: SOLC_VERSION.to_string(),
            optimization_used: 0,
            runs: 0,
            constructor_arguments: Bytes::new(),
            evm_version: "cancun".to_string(),
            library: String::new(),
            license_type: String::new(),
            proxy: 0,
            implementation: None,
            swarm_source: String::new(),
        };
        let original = Artifact { meta, input, output };
        let analysis = analyze(&original).unwrap();
        let instrumented = instrument_and_recompile_source_code(
            &HashMap::from([(PARENT, original.clone())]),
            &HashMap::from([(PARENT, analysis.clone())]),
        )
        .unwrap()
        .remove(&PARENT)
        .unwrap();

        Self { original, instrumented, analysis }
    }

    /// Use the same analysis for every contract in the trace, as they share one source file.
    fn analysis_for(&self, trace: &Trace) -> HashMap<Address, AnalysisResult> {
        trace.iter().map(|entry| (entry.code_address, self.analysis.clone())).collect()
    }
}

fn contract<'a>(artifact: &'a Artifact, name: &str) -> &'a Contract {
    artifact.output.contracts.values().find_map(|contracts| contracts.get(name)).unwrap()
}

/// A context in which `Parent` and `Child` are already deployed from `artifact`.
fn context(artifact: &Artifact) -> EdbContext<TestDB> {
    let mut db = CacheDB::new(TestDB::default());
    for (address, name) in [(PARENT, "Parent"), (CHILD, "Child")] {
        let code = contract(artifact, name).get_deployed_bytecode_bytes().unwrap().into_owned();
        let info = AccountInfo::from_bytecode(Bytecode::new_legacy(code)).with_nonce(1);
        db.insert_account_info(address, info);
    }
    Context::new(db, SpecId::CANCUN)
}

/// `context` with the limits lifted, as is done before collecting hook snapshots.
fn relaxed_context(artifact: &Artifact, tx: &TxEnv) -> (EdbContext<TestDB>, TxEnv) {
    let (mut ctx, mut tx) = (context(artifact), tx.clone());
    relax_evm_constraints(&mut ctx, &mut tx);
    (ctx, tx)
}

fn transaction(kind: TxKind, data: Bytes) -> TxEnv {
    TxEnv { caller: SENDER, kind, data, gas_limit: 10_000_000, ..Default::default() }
}

/// Call `Parent.run(CHILD, 42)`: a call, a create, a delegatecall and a reverted call.
fn run_transaction(fixture: &Fixture) -> TxEnv {
    let abi = contract(&fixture.original, "Parent").abi.as_ref().unwrap();
    let args = [DynSolValue::from(CHILD), DynSolValue::from(U256::from(42))];
    let data = abi.function("run").unwrap()[0].abi_encode_input(&args).unwrap();
    transaction(TxKind::Call(PARENT), data.into())
}

/// Deploy `Child(21)`. Returns the transaction, the constructor arguments and the new address.
fn deploy_transaction(fixture: &Fixture) -> (TxEnv, Bytes, Address) {
    let args = Bytes::from(U256::from(21).to_be_bytes::<32>());
    let code = contract(&fixture.original, "Child").get_bytecode_bytes().unwrap();
    let data = [code.as_ref().as_ref(), args.as_ref()].concat();
    (transaction(TxKind::Create, data.into()), args, SENDER.create(0))
}

fn assert_same_database(left: &CacheDB<TestDB>, right: &CacheDB<TestDB>) {
    let accounts = |db: &CacheDB<TestDB>| -> HashMap<Address, (AccountInfo, HashMap<U256, U256>)> {
        let account = |(address, account): (&Address, &revm::database::DbAccount)| {
            let storage = account.storage.iter().map(|(key, value)| (*key, *value)).collect();
            (*address, (account.info.clone(), storage))
        };
        db.cache.accounts.iter().map(account).collect()
    };
    assert_eq!(accounts(left), accounts(right));
}

fn assert_same_opcodes(left: &OpcodeSnapshots<TestDB>, right: &OpcodeSnapshots<TestDB>) {
    assert_eq!(left.len(), right.len());
    for (frame_id, left) in left.iter() {
        let right = &right[frame_id];
        let pcs = |snapshots: &[OpcodeSnapshot<TestDB>]| -> Vec<usize> {
            snapshots.iter().map(|snapshot| snapshot.pc).collect()
        };
        assert_eq!(pcs(left), pcs(right), "program counters in frame {frame_id}");
        for (left, right) in left.iter().zip(right) {
            assert_eq!(left.opcode, right.opcode);
            assert_eq!(left.target_address, right.target_address);
            assert_eq!(left.bytecode_address, right.bytecode_address);
            assert_eq!(left.memory, right.memory);
            assert_eq!(left.stack.to_vec(), right.stack.to_vec());
            assert_eq!(left.calldata, right.calldata);
            assert_eq!(left.transient_storage, right.transient_storage);
        }
        if let (Some(left), Some(right)) = (left.last(), right.last()) {
            assert_same_database(&left.database, &right.database);
        }
    }
}

fn assert_same_hooks(left: &HookSnapshots<TestDB>, right: &HookSnapshots<TestDB>) {
    assert_eq!(left.len(), right.len());
    for ((left_id, left), (right_id, right)) in left.iter().zip(right.iter()) {
        assert_eq!(left_id, right_id);
        assert_eq!(left.is_some(), right.is_some());
        let (Some(left), Some(right)) = (left, right) else { continue };
        assert_eq!(left.usid, right.usid);
        assert_eq!(left.target_address, right.target_address);
        assert_eq!(left.bytecode_address, right.bytecode_address);
        assert_eq!(left.locals, right.locals);
        assert_eq!(left.transient_storage, right.transient_storage);
        assert_same_database(&left.database, &right.database);
    }
}

/// The last hook snapshot recorded in the given frame.
fn last_hook(
    snapshots: &HookSnapshots<TestDB>,
    trace_id: usize,
    re_entry: usize,
) -> &HookSnapshot<TestDB> {
    let frame_id = ExecutionFrameId::new(trace_id, re_entry);
    snapshots
        .iter()
        .rev()
        .find_map(|(id, snapshot)| snapshot.as_ref().filter(|_| *id == frame_id))
        .unwrap_or_else(|| panic!("no hook snapshot in frame {frame_id}"))
}

fn assert_local(snapshot: &HookSnapshot<TestDB>, name: &str, expected: u64) {
    let expected = EdbSolValue(DynSolValue::Uint(U256::from(expected), 256));
    assert_eq!(snapshot.locals[name], Some(Arc::new(expected)), "value of {name}");
}

#[test]
fn snapshots_do_not_depend_on_context_type() {
    let fixture = Fixture::new();
    let tx = run_transaction(&fixture);

    let trace = record_trace(context(&fixture.original), tx.clone());
    let wrapper_trace = record_trace(WrapperContext(context(&fixture.original)), tx.clone());
    assert_eq!(format!("{trace:?}"), format!("{wrapper_trace:?}"));

    // Opcode snapshots
    let opcodes = record_opcodes(context(&fixture.original), tx.clone(), &trace);
    let wrapper_opcodes =
        record_opcodes(WrapperContext(context(&fixture.original)), tx.clone(), &trace);
    assert_same_opcodes(&opcodes, &wrapper_opcodes);

    // The parent frame is re-entered after each of its four sub-frames.
    let frames = [(0, 0), (1, 0), (0, 1), (2, 0), (0, 2), (3, 0), (0, 3), (4, 0), (0, 4)]
        .map(|(trace_id, re_entry)| ExecutionFrameId::new(trace_id, re_entry));
    assert_eq!(opcodes.len(), frames.len());
    for frame_id in &frames {
        assert!(!opcodes[frame_id].is_empty(), "no opcode snapshot in frame {frame_id}");
    }

    // Hook snapshots
    let analysis = fixture.analysis_for(&trace);
    let (ctx, relaxed_tx) = relaxed_context(&fixture.instrumented, &tx);
    let hooks = record_hooks(ctx.clone(), relaxed_tx.clone(), &trace, &analysis, vec![]);
    let wrapper_hooks = record_hooks(WrapperContext(ctx), relaxed_tx, &trace, &analysis, vec![]);
    assert_same_hooks(&hooks, &wrapper_hooks);

    let mut hook_frames: Vec<_> = hooks.iter().map(|(frame_id, _)| *frame_id).collect();
    hook_frames.dedup();
    assert_eq!(hook_frames, frames);

    let transient = |snapshot: &HookSnapshot<TestDB>, address: Address, slot: u64| {
        snapshot.transient_storage.get(&(address, U256::from(slot))).copied().unwrap_or_default()
    };

    let called = last_hook(&wrapper_hooks, 1, 0);
    assert_local(called, "increased", 43);
    assert_eq!(transient(called, CHILD, 1), U256::from(43));

    let created = last_hook(&wrapper_hooks, 2, 0);
    assert_eq!(created.target_address, PARENT.create(1));
    assert_local(created, "doubled", 86);

    let delegated = last_hook(&wrapper_hooks, 3, 0);
    assert_eq!((delegated.target_address, delegated.bytecode_address), (PARENT, CHILD));
    assert_local(delegated, "increased", 44);
    assert_eq!(transient(delegated, PARENT, 1), U256::from(44));
    assert_eq!(transient(delegated, CHILD, 1), U256::from(43));

    // The write made by the failing call is visible inside it and rolled back afterwards.
    let failing = last_hook(&wrapper_hooks, 4, 0);
    assert_local(failing, "rejected", 49);
    assert_eq!(transient(failing, CHILD, 2), U256::from(49));
    let returned = last_hook(&wrapper_hooks, 0, 4);
    assert_local(returned, "called", 43);
    assert_eq!(transient(returned, CHILD, 2), U256::ZERO);
}

#[test]
fn creation_hooks_do_not_depend_on_context_type() {
    let fixture = Fixture::new();
    let (tx, args, created) = deploy_transaction(&fixture);
    let trace = record_trace(context(&fixture.original), tx.clone());
    let analysis = fixture.analysis_for(&trace);

    // The transaction carries the original init code, so snapshots exist only if it is replaced.
    let creation_hooks = vec![(
        contract(&fixture.original, "Child"),
        contract(&fixture.instrumented, "Child"),
        &args,
    )];
    let (ctx, tx) = relaxed_context(&fixture.original, &tx);
    let hooks = record_hooks(ctx.clone(), tx.clone(), &trace, &analysis, creation_hooks.clone());
    let wrapper_hooks = record_hooks(WrapperContext(ctx), tx, &trace, &analysis, creation_hooks);
    assert_same_hooks(&hooks, &wrapper_hooks);

    let snapshot = last_hook(&wrapper_hooks, 0, 0);
    assert_eq!(snapshot.target_address, created);
    assert_local(snapshot, "doubled", 42);
}

#[test]
fn tweaked_code_does_not_depend_on_context_type() {
    fn tweak<CTX: TestContext>(ctx: CTX, tx: TxEnv, mut inspector: TweakInspector<'_>) -> Bytes {
        inspect(ctx, tx, &mut inspector);
        inspector.into_deployed_code().unwrap()
    }

    let fixture = Fixture::new();
    let (tx, args, created) = deploy_transaction(&fixture);
    let original = contract(&fixture.original, "Child");
    let instrumented = contract(&fixture.instrumented, "Child");
    let expected = instrumented.get_deployed_bytecode_bytes().unwrap().into_owned();
    let inspector = || TweakInspector::new(created, original, instrumented, &args);

    let (ctx, tx) = relaxed_context(&fixture.original, &tx);
    assert_eq!(tweak(ctx.clone(), tx.clone(), inspector()), expected);
    assert_eq!(tweak(WrapperContext(ctx), tx, inspector()), expected);
}
