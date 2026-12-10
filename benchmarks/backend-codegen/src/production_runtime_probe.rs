use anyhow::{Context as _, Result, anyhow, bail};
use libloading::Library;
use ogma_embedding::{
    ABI_MINOR, ABI_VERSION, COMPLETION_NORMAL, Engine, EngineConfig, ExecutionCompletion,
    ExecutionRequest, OgmaCompletion, OgmaContextHandle, OgmaHandle, OgmaHostFunctionDescriptor,
    OgmaRuntime, OgmaStatus, SIGNATURE_GENERIC, SIGNATURE_ID_GENERIC, Value,
    ogma_context_collect_unrooted, ogma_context_create_number,
};
use serde::Deserialize;
use std::{env, ffi::c_void, fs, path::PathBuf, time::Instant};

type NativeBranch = unsafe extern "C" fn() -> f64;

#[derive(Deserialize)]
struct ProbeInput {
    library_path: PathBuf,
    function_symbol: String,
    artifact_paths: Vec<PathBuf>,
    expected: f64,
}

struct CallbackState {
    native: NativeBranch,
    calls: u64,
    collections: u64,
}

unsafe extern "C-unwind" fn native_callback(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    _arguments: *const OgmaHandle,
    arguments_len: usize,
    completion: *mut OgmaCompletion,
    user_data: *mut c_void,
) -> OgmaStatus {
    if runtime.is_null() || arguments_len != 0 || completion.is_null() || user_data.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // SAFETY: CallbackState is boxed before Runtime/Context and lives until both drop.
    let state = unsafe { &mut *user_data.cast::<CallbackState>() };
    // SAFETY: the loaded shared library remains alive until after this callback is unregistered.
    let number = unsafe { (state.native)() };
    let mut handle = OgmaHandle::default();
    // SAFETY: Runtime and Context are the active callback pair.
    let status = unsafe { ogma_context_create_number(runtime, context, number, &mut handle) };
    if status != OgmaStatus::OK {
        return status;
    }
    // The temporary callback handle must survive a real collection.
    // SAFETY: this is the currently active callback context.
    let status = unsafe { ogma_context_collect_unrooted(runtime, context) };
    if status != OgmaStatus::OK {
        return status;
    }
    state.calls = state.calls.saturating_add(1);
    state.collections = state.collections.saturating_add(1);
    // SAFETY: the host dispatcher supplied writable completion storage.
    unsafe {
        completion.write(OgmaCompletion {
            kind: COMPLETION_NORMAL,
            reserved: 0,
            value: handle,
        });
    }
    OgmaStatus::OK
}

fn function_id(context: &ogma_embedding::Context<'_>, name: &str) -> Result<String> {
    context
        .functions()
        .map_err(|error| anyhow!("list production Runtime functions: {error:?}"))?
        .into_iter()
        .find(|function| function.name == name)
        .map(|function| function.id)
        .ok_or_else(|| anyhow!("production Runtime did not load function {name}"))
}

fn execute(
    context: &mut ogma_embedding::Context<'_>,
    id: &str,
    arguments: &[Value],
    expected: f64,
    label: &str,
) -> Result<()> {
    let report = context
        .execute(id, arguments, ExecutionRequest::default())
        .map_err(|error| anyhow!("{label}: production Runtime execution failed: {error:?}"))?;
    let result = match report.completion {
        ExecutionCompletion::Return(value) => value
            .as_number()
            .with_context(|| format!("{label}: returned a non-Number"))?,
        ExecutionCompletion::Throw(value) => bail!("{label}: returned Throw ({value:?})"),
        ExecutionCompletion::Interrupted(reason) => bail!("{label}: interrupted: {reason:?}"),
    };
    if result.to_bits() != expected.to_bits() {
        bail!("{label}: got {result}, expected {expected}");
    }
    Ok(())
}

fn measure(
    context: &mut ogma_embedding::Context<'_>,
    id: &str,
    arguments: &[Value],
    expected: f64,
    iterations: usize,
    label: &str,
) -> Result<f64> {
    let start = Instant::now();
    for _ in 0..iterations {
        execute(context, id, arguments, expected, label)?;
    }
    Ok(start.elapsed().as_nanos() as f64 / iterations as f64)
}

fn percentile(samples: &[f64], q: f64) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[((sorted.len() - 1) as f64 * q).ceil() as usize]
}

fn run(input: ProbeInput) -> Result<serde_json::Value> {
    const HOST_NAME: &str = "ogm62_native_branch";
    const WARMUPS: usize = 3;
    const SAMPLES: usize = 101;
    const ITERATIONS: usize = 1_000;

    // Declaration order ensures Library and user_data outlive Runtime/Context.
    let library = unsafe { Library::new(&input.library_path) }
        .with_context(|| format!("load {}", input.library_path.display()))?;
    let symbol = format!("{}\0", input.function_symbol);
    let native: NativeBranch = unsafe {
        *library
            .get(symbol.as_bytes())
            .with_context(|| format!("resolve {}", input.function_symbol))?
    };
    let mut state = Box::new(CallbackState {
        native,
        calls: 0,
        collections: 0,
    });
    let engine = Engine::new(EngineConfig::default())
        .map_err(|error| anyhow!("create production Engine: {error:?}"))?;
    let mut runtime = engine
        .create_runtime()
        .map_err(|error| anyhow!("create production Runtime: {error:?}"))?;
    let mut context = runtime
        .create_context()
        .map_err(|error| anyhow!("create production Context: {error:?}"))?;
    let artifacts = input
        .artifact_paths
        .iter()
        .map(|path| fs::read(path).with_context(|| format!("read {}", path.display())))
        .collect::<Result<Vec<_>>>()?;
    context
        .load_module(artifacts.iter().map(Vec::as_slice))
        .map_err(|error| anyhow!("load production OGMB module: {error:?}"))?;

    let interpreter = function_id(&context, "ogm62_source_branch")?;
    let native_dispatch = function_id(&context, "ogm62_native_dispatch")?;
    let user_data = (&mut *state as *mut CallbackState).cast::<c_void>();
    let name = HOST_NAME.as_bytes();
    let mut inline_name = [0_u8; 128];
    inline_name[..name.len()].copy_from_slice(name);
    let descriptor = OgmaHostFunctionDescriptor {
        struct_size: std::mem::size_of::<OgmaHostFunctionDescriptor>() as u32,
        descriptor_version: 1,
        abi_major: ABI_VERSION,
        abi_minor: ABI_MINOR,
        reserved: 0,
        function_id: 0x6f67_6d61_0000_0062,
        name: inline_name,
        name_len: name.len() as u16,
        reserved_name: 0,
        signature: SIGNATURE_GENERIC,
        signature_id: SIGNATURE_ID_GENERIC,
        effects: 0,
        reserved_effects: 0,
        required_capabilities: 0,
        primitive_f64_thunk: None,
        number_handle_f64_thunk: None,
        generic_callback: Some(native_callback),
        user_data,
    };
    // SAFETY: callback function and user_data stay alive through Context destruction.
    let slot = unsafe { context.register_c_host_function(&descriptor) }
        .map_err(|error| anyhow!("register production callback: {error:?}"))?;
    let mut persistent = None;
    let result = (|| -> Result<serde_json::Value> {
        let handle = context
            .create_host_function(slot)
            .map_err(|error| anyhow!("create host Function: {error:?}"))?;
        persistent = Some(handle);
        let callback_value = context
            .resolve(handle)
            .map_err(|error| anyhow!("resolve host Function: {error:?}"))?;

        // The compiler-produced wrapper receives the registered host Function
        // as an ordinary argument; no ambient global binding is involved.
        execute(
            &mut context,
            &interpreter,
            &[],
            input.expected,
            "interpreter reference",
        )?;
        execute(
            &mut context,
            &native_dispatch,
            std::slice::from_ref(&callback_value),
            input.expected,
            "native production ABI",
        )?;

        let mut interpreter_samples = Vec::with_capacity(SAMPLES);
        let mut native_samples = Vec::with_capacity(SAMPLES);
        for warmup in 0..WARMUPS {
            if warmup % 2 == 0 {
                measure(
                    &mut context,
                    &interpreter,
                    &[],
                    input.expected,
                    ITERATIONS,
                    "interpreter warmup",
                )?;
                measure(
                    &mut context,
                    &native_dispatch,
                    std::slice::from_ref(&callback_value),
                    input.expected,
                    ITERATIONS,
                    "native warmup",
                )?;
            } else {
                measure(
                    &mut context,
                    &native_dispatch,
                    std::slice::from_ref(&callback_value),
                    input.expected,
                    ITERATIONS,
                    "native warmup",
                )?;
                measure(
                    &mut context,
                    &interpreter,
                    &[],
                    input.expected,
                    ITERATIONS,
                    "interpreter warmup",
                )?;
            }
        }
        for sample in 0..SAMPLES {
            if sample % 2 == 0 {
                interpreter_samples.push(measure(
                    &mut context,
                    &interpreter,
                    &[],
                    input.expected,
                    ITERATIONS,
                    "interpreter sample",
                )?);
                native_samples.push(measure(
                    &mut context,
                    &native_dispatch,
                    std::slice::from_ref(&callback_value),
                    input.expected,
                    ITERATIONS,
                    "native sample",
                )?);
            } else {
                native_samples.push(measure(
                    &mut context,
                    &native_dispatch,
                    std::slice::from_ref(&callback_value),
                    input.expected,
                    ITERATIONS,
                    "native sample",
                )?);
                interpreter_samples.push(measure(
                    &mut context,
                    &interpreter,
                    &[],
                    input.expected,
                    ITERATIONS,
                    "interpreter sample",
                )?);
            }
        }

        // One native dispatch is executed before timing as a correctness
        // validation; it is additional to the measured warmups and samples.
        let validation_calls = 1_u64;
        let measurement_calls = ((WARMUPS + SAMPLES) * ITERATIONS) as u64;
        let expected_calls = validation_calls + measurement_calls;
        if state.calls != expected_calls || state.collections != state.calls {
            bail!(
                "callback/GC counts mismatch: calls={}, collections={}, expected={expected_calls}",
                state.calls,
                state.collections
            );
        }
        Ok(serde_json::json!({
            "status": "passed",
            "runtime": "production ogma-embedding Engine -> Runtime -> Context",
            "portable_module": "same production compiler OGMB module",
            "interpreter_function": "ogm62_source_branch",
            "native_dispatch_function": "ogm62_native_dispatch",
            "native_backend_function": input.function_symbol,
            "host_callback": HOST_NAME,
            "host_abi": {
                "contract": "production Ogma ABI v1 C host callback descriptor",
                "callback_dispatch": "Context::register_c_host_function + Context::create_host_function",
                "result_conversion": "ogma_context_create_number",
                "callback_gc": "ogma_context_collect_unrooted",
                "forced_collection_per_callback": true
            },
            "interpreter_return": input.expected,
            "native_return": input.expected,
            "observable_results_match": true,
            "callback_invocations": state.calls,
            "validation_calls": validation_calls,
            "measurement_calls": measurement_calls,
            "forced_collections": state.collections,
            "paired_timing": {
                "warmups": WARMUPS,
                "samples": SAMPLES,
                "iterations_per_sample": ITERATIONS,
                "interpreter_ns_per_call": {
                    "p50_ns": percentile(&interpreter_samples, 0.50),
                    "p95_ns": percentile(&interpreter_samples, 0.95),
                    "p99_ns": percentile(&interpreter_samples, 0.99),
                    "raw_samples_ns": interpreter_samples
                },
                "native_via_production_abi_ns_per_call": {
                    "p50_ns": percentile(&native_samples, 0.50),
                    "p95_ns": percentile(&native_samples, 0.95),
                    "p99_ns": percentile(&native_samples, 0.99),
                    "raw_samples_ns": native_samples
                },
                "timing_scope": "whole Context::execute; native path includes wrapper and C callback"
            },
            "limitations": [
                "one exact-profile no-argument Number/F64 branch, dispatched through a JavaScript wrapper and host callback",
                "feasibility probe only; not a production AOT dispatcher or general Core IR lowering",
                "no compiler-inserted native GC stack maps, frame lifecycle or direct Runtime dispatch"
            ]
        }))
    })();

    let unregister = context
        .unregister_host_function(slot)
        .map_err(|error| anyhow!("unregister production callback: {error:?}"));
    let release = match persistent.take() {
        Some(handle) => context
            .release(handle)
            .map_err(|error| anyhow!("release host Function root: {error:?}")),
        None => Ok(()),
    };
    unregister?;
    release?;
    result
}

fn main() -> Result<()> {
    let manifest = env::args_os()
        .nth(1)
        .context("usage: ogma-production-runtime-probe <input.json>")?;
    let input: ProbeInput = serde_json::from_slice(&fs::read(manifest)?)?;
    let report = run(input)?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}
