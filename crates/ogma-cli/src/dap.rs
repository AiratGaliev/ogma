//! CLI launch/attach composition for the optional DAP transport.

use crate::artifact::{read_artifact, read_unit, verify_artifact};
use ogma_dap::{DapError, DapServer, DebuggeeExit, DebuggeeProvider, DebuggeeSession};
use ogma_embedding::{
    Breakpoint, CancellationToken, DebugSourceFile, DebuggerHandle, Engine, EngineConfig,
    ExecutionCompletion, ExecutionRequest, JobPumpOutcome, PersistentCompletion,
};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

enum StartupCommand {
    SetBreakpoint {
        source_id: String,
        line: u32,
        column: Option<u32>,
        sha256: Option<String>,
        reply: SyncSender<Result<Breakpoint, String>>,
    },
    RemoveBreakpoint {
        id: String,
        reply: SyncSender<Result<bool, String>>,
    },
    Start {
        stop_on_entry: bool,
        reply: SyncSender<Result<(), String>>,
    },
    Shutdown,
}

struct ReadySession {
    debugger: DebuggerHandle,
    sources: Vec<DebugSourceFile>,
}

struct CliDebuggeeSession {
    debugger: DebuggerHandle,
    sources: Vec<DebugSourceFile>,
    source_root: PathBuf,
    startup: Option<SyncSender<StartupCommand>>,
    cancellation: CancellationToken,
    completion: Receiver<DebuggeeExit>,
    cached_exit: Option<DebuggeeExit>,
    worker: Option<JoinHandle<()>>,
    stop_on_entry: bool,
}

struct CliProvider;

impl DebuggeeProvider for CliProvider {
    fn launch(
        &mut self,
        arguments: &Map<String, Value>,
    ) -> Result<Box<dyn DebuggeeSession>, DapError> {
        let program = required_string(arguments, "program")?;
        let cwd = optional_directory(arguments, "cwd")?.unwrap_or(std::env::current_dir()?);
        let program = Path::new(program);
        let program = if program.is_absolute() {
            program.to_path_buf()
        } else {
            cwd.join(program)
        };
        let program = std::fs::canonicalize(&program).map_err(|error| {
            DapError::new(format!(
                "cannot resolve launch program {}: {error}",
                program.display()
            ))
        })?;
        let source_root =
            optional_directory(arguments, "sourceRoot")?.unwrap_or_else(|| cwd.clone());
        let stop_on_entry = optional_bool(arguments, "stopOnEntry")?.unwrap_or(false);
        let fuel = optional_u64(arguments, "fuel")?;
        let timeout = optional_u64(arguments, "timeoutMs")?.map(Duration::from_millis);
        let bytes = read_artifact(&program).map_err(DapError::new)?;
        let verified = verify_artifact(&bytes).map_err(DapError::new)?;
        let unit = read_unit(&program, &bytes).map_err(DapError::new)?;
        let (artifacts, entry_function, source_override) = match unit {
            Some(unit) => {
                if unit.manifest.module.is_some()
                    || !unit.dependencies.is_empty()
                    || !unit.manifest.resolved_requests.is_empty()
                {
                    return Err(DapError::new(
                        "DAP launch currently supports Script compilation units only; ESM module-graph debugging is not yet implemented",
                    ));
                }
                (
                    unit.artifacts,
                    unit.manifest.entry_function,
                    Some((unit.manifest.source.id, unit.manifest.source.path)),
                )
            }
            None => {
                let entry = verified
                    .manifest
                    .pointer("/metadata/function/id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        DapError::new("verified artifact is missing its entry function identity")
                    })?;
                (vec![bytes], entry.to_owned(), None)
            }
        };

        let cancellation = CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let (startup_tx, startup_rx) = mpsc::sync_channel::<StartupCommand>(64);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<ReadySession, String>>(1);
        let (completion_tx, completion_rx) = mpsc::sync_channel::<DebuggeeExit>(1);
        let worker = spawn_debuggee(DebuggeeWorkerConfig {
            artifacts,
            entry_function,
            fuel,
            timeout,
            cancellation: worker_cancellation,
            startup: startup_rx,
            ready: ready_tx,
            completion: completion_tx,
        })?;
        let ready = ready_rx
            .recv()
            .map_err(|_| DapError::new("debuggee worker stopped before initializing the Runtime"))?
            .map_err(DapError::new)?;
        let mut sources = ready.sources;
        if let Some((source_id, source_path)) = source_override {
            let source = sources
                .iter_mut()
                .find(|source| source.source_id == source_id)
                .ok_or_else(|| {
                    DapError::new(
                        "verified compilation-unit source identity is missing from Debugger API metadata",
                    )
                })?;
            source.path = source_path;
        }
        Ok(Box::new(CliDebuggeeSession {
            debugger: ready.debugger,
            sources,
            source_root,
            startup: Some(startup_tx),
            cancellation,
            completion: completion_rx,
            cached_exit: None,
            worker: Some(worker),
            stop_on_entry,
        }))
    }

    fn attach(
        &mut self,
        _arguments: &Map<String, Value>,
    ) -> Result<Box<dyn DebuggeeSession>, DapError> {
        Err(DapError::new(
            "the CLI DAP command launches local Script artifacts; embed ogma-dap and use serve_attached_stdio to attach to a host-owned Runtime/Context session",
        ))
    }
}

struct DebuggeeWorkerConfig {
    artifacts: Vec<Vec<u8>>,
    entry_function: String,
    fuel: Option<u64>,
    timeout: Option<Duration>,
    cancellation: CancellationToken,
    startup: Receiver<StartupCommand>,
    ready: SyncSender<Result<ReadySession, String>>,
    completion: SyncSender<DebuggeeExit>,
}

fn spawn_debuggee(config: DebuggeeWorkerConfig) -> Result<JoinHandle<()>, DapError> {
    let DebuggeeWorkerConfig {
        artifacts,
        entry_function,
        fuel,
        timeout,
        cancellation,
        startup,
        ready,
        completion,
    } = config;
    let worker = thread::Builder::new()
        .name("ogma-dap-debuggee".to_owned())
        .spawn(move || {
            let engine = match Engine::new(EngineConfig::default()) {
                Ok(engine) => engine,
                Err(error) => {
                    let _ = ready.send(Err(format!("cannot create Ogma Engine: {error:?}")));
                    return;
                }
            };
            let mut runtime = match engine.create_runtime() {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready.send(Err(format!("cannot create Ogma Runtime: {error:?}")));
                    return;
                }
            };
            let mut context = match runtime.create_context() {
                Ok(context) => context,
                Err(error) => {
                    let _ = ready.send(Err(format!("cannot create Ogma Context: {error:?}")));
                    return;
                }
            };
            if let Err(error) = context.load_module(artifacts.iter()) {
                let _ = ready.send(Err(format!("cannot load verified compilation unit: {error:?}")));
                return;
            }
            let (mut debugger, handle) = match context.create_debugger_session() {
                Ok(session) => session,
                Err(error) => {
                    let _ = ready.send(Err(format!("cannot create Debugger API session: {error:?}")));
                    return;
                }
            };
            let sources = match debugger.source_files() {
                Ok(sources) => sources,
                Err(error) => {
                    let _ = ready.send(Err(format!("cannot read debugger source metadata: {error}")));
                    return;
                }
            };
            if ready.send(Ok(ReadySession { debugger: handle, sources })).is_err() {
                return;
            }

            let mut deadline = None;
            loop {
                match startup.recv() {
                    Ok(StartupCommand::SetBreakpoint { source_id, line, column, sha256, reply }) => {
                        let _ = reply.send(
                            debugger.set_breakpoint(source_id, line, column, sha256, None)
                                .map_err(|error| error.to_string()),
                        );
                    }
                    Ok(StartupCommand::RemoveBreakpoint { id, reply }) => {
                        let _ = reply.send(debugger.remove_breakpoint(&id).map_err(|error| error.to_string()));
                    }
                    Ok(StartupCommand::Start { stop_on_entry, reply }) => {
                        let mut result = if stop_on_entry {
                            debugger.request_pause().map_err(|error| error.to_string())
                        } else {
                            Ok(())
                        };
                        if result.is_ok() {
                            deadline = match timeout {
                                Some(duration) => match Instant::now().checked_add(duration) {
                                    Some(deadline) => Some(deadline),
                                    None => {
                                        result = Err("timeoutMs exceeds the supported monotonic deadline range".to_owned());
                                        None
                                    }
                                },
                                None => None,
                            };
                        }
                        let success = result.is_ok();
                        let _ = reply.send(result);
                        if success { break; }
                    }
                    Ok(StartupCommand::Shutdown) => {
                        let _ = completion.send(DebuggeeExit {
                            exit_code: 0,
                            message: None,
                        });
                        return;
                    }
                    Err(_) => return,
                }
            }

            let request = ExecutionRequest {
                cancellation: Some(cancellation.clone()),
                instruction_budget: fuel,
                deadline,
                ..ExecutionRequest::default()
            };
            let job_request = request.clone();
            let exit = match context.execute_debugged(
                &entry_function,
                &[],
                request,
                &mut debugger,
            ) {
                Ok(report) => match report.completion {
                    ExecutionCompletion::Return(_) => match pump_promise_jobs(&mut context, job_request) {
                        Ok(()) => DebuggeeExit { exit_code: 0, message: None },
                        Err(message) => DebuggeeExit { exit_code: 1, message: Some(message) },
                    },
                    ExecutionCompletion::Throw(_) => DebuggeeExit {
                        exit_code: 1,
                        message: Some("Ogma execution completed with an uncaught JavaScript exception".to_owned()),
                    },
                    ExecutionCompletion::Interrupted(reason) => DebuggeeExit {
                        exit_code: 1,
                        message: Some(format!("Ogma execution was interrupted: {reason:?}")),
                    },
                },
                Err(error) => DebuggeeExit {
                    exit_code: 1,
                    message: Some(format!("Ogma execution failed: {error:?}")),
                },
            };
            let _ = completion.send(exit);
        })
        .map_err(|error| DapError::new(format!("cannot start Ogma DAP debuggee thread: {error}")))?;
    Ok(worker)
}

fn pump_promise_jobs(
    context: &mut ogma_embedding::Context<'_>,
    request: ExecutionRequest,
) -> Result<(), String> {
    let job_capacity = EngineConfig::default().max_pending_jobs;
    let report = context
        .run_promise_jobs_until_idle_with_request(Some(job_capacity), request)
        .map_err(|error| format!("PromiseJobs pump failed: {error:?}"))?;
    match report.outcome {
        JobPumpOutcome::Progress | JobPumpOutcome::Idle => Ok(()),
        JobPumpOutcome::PendingExternalWork => Err(
            "PromiseJobs has pending host work; the CLI DAP host has no external executor"
                .to_owned(),
        ),
        JobPumpOutcome::BudgetExhausted => Err("PromiseJobs work budget exhausted".to_owned()),
        JobPumpOutcome::Interrupted => Err(format!(
            "PromiseJob execution was interrupted: {:?}",
            report.interruption,
        )),
        JobPumpOutcome::Paused => Err("Runtime PromiseJobs queue is paused".to_owned()),
        JobPumpOutcome::Shutdown => Err("Runtime PromiseJobs queue is shut down".to_owned()),
        JobPumpOutcome::JobThrew => {
            if let Some(PersistentCompletion::Throw(handle)) = report.completion {
                context.release(handle).map_err(|error| {
                    format!("cannot release PromiseJob exception root: {error:?}")
                })?;
            }
            Err("a PromiseJob completed with an uncaught JavaScript exception".to_owned())
        }
    }
}

impl DebuggeeSession for CliDebuggeeSession {
    fn debugger(&self) -> &dyn ogma_embedding::DebuggerPort {
        &self.debugger
    }

    fn source_files(&self) -> &[DebugSourceFile] {
        &self.sources
    }

    fn source_root(&self) -> &Path {
        &self.source_root
    }

    fn set_breakpoint(
        &mut self,
        source_id: String,
        line: u32,
        column: Option<u32>,
        sha256: Option<String>,
    ) -> Result<Breakpoint, DapError> {
        if let Some(startup) = self.startup.as_ref() {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            startup
                .send(StartupCommand::SetBreakpoint {
                    source_id,
                    line,
                    column,
                    sha256,
                    reply: reply_tx,
                })
                .map_err(|_| DapError::new("debuggee stopped before breakpoint registration"))?;
            return reply_rx
                .recv()
                .map_err(|_| DapError::new("debuggee dropped breakpoint response"))?
                .map_err(DapError::new);
        }
        self.debugger
            .set_breakpoint(source_id, line, column, sha256, None)
            .map_err(Into::into)
    }

    fn remove_breakpoint(&mut self, id: &str) -> Result<bool, DapError> {
        if let Some(startup) = self.startup.as_ref() {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            startup
                .send(StartupCommand::RemoveBreakpoint {
                    id: id.to_owned(),
                    reply: reply_tx,
                })
                .map_err(|_| DapError::new("debuggee stopped before breakpoint removal"))?;
            return reply_rx
                .recv()
                .map_err(|_| DapError::new("debuggee dropped breakpoint removal response"))?
                .map_err(DapError::new);
        }
        self.debugger
            .remove_breakpoint(id.to_owned())
            .map_err(Into::into)
    }

    fn start(&mut self) -> Result<(), DapError> {
        let startup = self
            .startup
            .take()
            .ok_or_else(|| DapError::new("debuggee execution was already started"))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        startup
            .send(StartupCommand::Start {
                stop_on_entry: self.stop_on_entry,
                reply: reply_tx,
            })
            .map_err(|_| DapError::new("debuggee stopped before execution started"))?;
        reply_rx
            .recv()
            .map_err(|_| DapError::new("debuggee dropped start response"))?
            .map_err(DapError::new)?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.debugger.backend_capabilities().get("safeInspection") == Some(&true) {
                return Ok(());
            }
            match self.completion.try_recv() {
                Ok(exit) => {
                    self.cached_exit = Some(exit);
                    return Ok(());
                }
                Err(TryRecvError::Disconnected) => {
                    return Err(DapError::new(
                        "debuggee exited without reporting a completion",
                    ));
                }
                Err(TryRecvError::Empty) => thread::sleep(Duration::from_millis(1)),
            }
        }
        Err(DapError::new(
            "debuggee did not enter the interpreter within five seconds",
        ))
    }

    fn disconnect(&mut self, terminate_debuggee: bool) -> Result<(), DapError> {
        if terminate_debuggee {
            self.cancellation.cancel();
        }
        if let Some(startup) = self.startup.take() {
            let _ = startup.send(StartupCommand::Shutdown);
        } else if self.debugger.backend_capabilities().get("safeInspection") == Some(&true) {
            self.debugger.detach()?;
        }
        if let Some(worker) = self.worker.take()
            && worker.is_finished()
        {
            let _ = worker.join();
        }
        Ok(())
    }

    fn terminate(&mut self) -> Result<(), DapError> {
        self.cancellation.cancel();
        if let Some(startup) = self.startup.take() {
            let _ = startup.send(StartupCommand::Shutdown);
        } else if self.debugger.backend_capabilities().get("safeInspection") == Some(&true) {
            // A paused VM waits for a debugger command rather than polling cancellation.
            // Detach releases that pause; the next VM safe point observes cancellation.
            self.debugger.detach()?;
        }
        Ok(())
    }

    fn take_exit(&mut self) -> Option<DebuggeeExit> {
        if let Some(exit) = self.cached_exit.take() {
            return Some(exit);
        }
        match self.completion.try_recv() {
            Ok(exit) => Some(exit),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(DebuggeeExit {
                exit_code: 1,
                message: Some("Ogma debuggee terminated without a completion report".to_owned()),
            }),
        }
    }

    fn is_finished(&self) -> bool {
        false
    }
}

fn required_string<'a>(arguments: &'a Map<String, Value>, key: &str) -> Result<&'a str, DapError> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            DapError::new(format!(
                "launch argument {key:?} must be a non-empty string"
            ))
        })
}

fn optional_bool(arguments: &Map<String, Value>, key: &str) -> Result<Option<bool>, DapError> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| DapError::new(format!("launch argument {key:?} must be a boolean"))),
    }
}

fn optional_u64(arguments: &Map<String, Value>, key: &str) -> Result<Option<u64>, DapError> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|number| *number > 0)
            .map(Some)
            .ok_or_else(|| {
                DapError::new(format!(
                    "launch argument {key:?} must be a positive integer"
                ))
            }),
    }
}

fn optional_directory(
    arguments: &Map<String, Value>,
    key: &str,
) -> Result<Option<PathBuf>, DapError> {
    let Some(value) = arguments.get(key) else {
        return Ok(None);
    };
    let path = value
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            DapError::new(format!("launch argument {key:?} must be a directory path"))
        })?;
    let path = std::fs::canonicalize(path)
        .map_err(|error| DapError::new(format!("cannot resolve {key} {}: {error}", path)))?;
    if !path.is_dir() {
        return Err(DapError::new(format!(
            "launch argument {key:?} is not a directory"
        )));
    }
    Ok(Some(path))
}

/// Starts the optional stdio DAP server.
pub(crate) fn run(arguments: &[String]) -> u8 {
    if !arguments.is_empty() && arguments != ["--stdio"] {
        eprintln!("usage: ogma dap [--stdio]");
        return crate::cli::EXIT_USAGE;
    }
    if let Err(error) = DapServer::new(CliProvider).serve_stdio() {
        eprintln!("Ogma DAP server failed: {error}");
        return crate::cli::EXIT_IO;
    }
    crate::cli::EXIT_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::{CompileOptions, SourceGoal, SourceLanguage, compile_file};
    use ogma_embedding::DebuggerEvent;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(1);

    fn test_directory() -> PathBuf {
        let id = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("ogma-dap-cli-{}-{id}", std::process::id()))
    }

    #[test]
    fn cli_terminate_resumes_a_paused_debuggee_and_waits_for_execution_completion() {
        let directory = test_directory();
        std::fs::create_dir_all(&directory).expect("create temporary workspace");
        let source_path = directory.join("main.ts");
        let artifact_path = directory.join("main.ogmb");
        std::fs::write(
            &source_path,
            "let answer: number = 40;\nanswer = answer + 2;\n",
        )
        .expect("write TypeScript termination fixture");

        compile_file(CompileOptions {
            source: source_path,
            output: artifact_path.clone(),
            goal: SourceGoal::Script,
            language: SourceLanguage::TypeScript,
            emit: Default::default(),
            node_package_resolver: None,
            host_modules: Vec::new(),
            native_output_directory: None,
        })
        .expect("compile TypeScript termination fixture");

        let mut arguments = Map::new();
        arguments.insert(
            "program".to_owned(),
            Value::String(artifact_path.to_string_lossy().into_owned()),
        );
        arguments.insert(
            "cwd".to_owned(),
            Value::String(directory.to_string_lossy().into_owned()),
        );
        arguments.insert("stopOnEntry".to_owned(), Value::Bool(true));

        let mut provider = CliProvider;
        let mut session = provider
            .launch(&arguments)
            .expect("launch verified TypeScript compilation unit");
        session
            .start()
            .expect("start debuggee with stopOnEntry enabled");

        let event = session
            .debugger()
            .recv_event_timeout(Duration::from_secs(5))
            .expect("read stop-on-entry event")
            .expect("stopOnEntry pauses before executing the first statement");
        assert!(
            matches!(event, DebuggerEvent::Stopped(ref stopped) if stopped.reason == "pause"),
            "expected a pause before termination, got {event:?}"
        );

        session
            .terminate()
            .expect("terminate cancels the execution and releases the paused VM");
        let deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            if let Some(exit) = session.take_exit() {
                break exit;
            }
            assert!(
                Instant::now() < deadline,
                "terminated debuggee did not report execution completion"
            );
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(exit.exit_code, 1, "cancelled debuggee exit: {exit:?}");
        assert_eq!(
            session
                .debugger()
                .backend_capabilities()
                .get("executionFinished"),
            Some(&true),
            "termination must not be reported as complete until the VM finishes"
        );
        session
            .disconnect(false)
            .expect("join the completed debuggee worker");
        std::fs::remove_dir_all(directory).expect("remove temporary workspace");
    }

    #[test]
    fn cli_launch_debugs_real_typescript_artifact_and_detaches_cleanly() {
        let directory = test_directory();
        std::fs::create_dir_all(&directory).expect("create temporary workspace");
        let source_path = directory.join("main.ts");
        let artifact_path = directory.join("main.ogmb");
        std::fs::write(
            &source_path,
            "let answer: number = 40;\nanswer = answer + 2;\nanswer = answer + 3;\n",
        )
        .expect("write TypeScript fixture");

        compile_file(CompileOptions {
            source: source_path,
            output: artifact_path.clone(),
            goal: SourceGoal::Script,
            language: SourceLanguage::TypeScript,
            emit: Default::default(),
            node_package_resolver: None,
            host_modules: Vec::new(),
            native_output_directory: None,
        })
        .expect("compile real TypeScript fixture");

        let mut arguments = Map::new();
        arguments.insert(
            "program".to_owned(),
            Value::String(artifact_path.to_string_lossy().into_owned()),
        );
        arguments.insert(
            "cwd".to_owned(),
            Value::String(directory.to_string_lossy().into_owned()),
        );
        arguments.insert(
            "sourceRoot".to_owned(),
            Value::String(directory.to_string_lossy().into_owned()),
        );

        let mut provider = CliProvider;
        let mut session = provider
            .launch(&arguments)
            .expect("launch verified compilation unit");
        let source = session
            .source_files()
            .iter()
            .find(|source| source.path == "main.ts")
            .expect("loaded TypeScript source metadata")
            .clone();
        let breakpoint = session
            .set_breakpoint(source.source_id.clone(), 2, None, source.sha256.clone())
            .expect("register initial source breakpoint");
        assert!(breakpoint.verified, "breakpoint: {breakpoint:?}");
        assert!(
            session
                .remove_breakpoint(&breakpoint.id)
                .expect("remove initial breakpoint before execution")
        );
        let breakpoint = session
            .set_breakpoint(source.source_id.clone(), 2, None, source.sha256.clone())
            .expect("register source breakpoint after removal");
        assert!(
            breakpoint.verified,
            "replacement breakpoint: {breakpoint:?}"
        );

        session.start().expect("start debuggee after configuration");
        let deadline = Instant::now() + Duration::from_secs(5);
        let stopped = loop {
            if let Some(DebuggerEvent::Stopped(stopped)) = session
                .debugger()
                .recv_event_timeout(Duration::from_millis(25))
                .expect("read debugger event")
            {
                break stopped;
            }
            assert!(
                Instant::now() < deadline,
                "debuggee did not hit the TypeScript source breakpoint"
            );
        };
        assert_eq!(stopped.reason, "breakpoint");
        assert_eq!(
            stopped
                .location
                .as_ref()
                .and_then(|location| location.source_id.as_deref()),
            Some(source.source_id.as_str())
        );
        assert_eq!(
            stopped
                .location
                .as_ref()
                .and_then(|location| location.start)
                .map(|position| position.line),
            Some(2)
        );

        let stack = session
            .debugger()
            .get_stack()
            .expect("inspect paused call stack");
        let frame = stack.first().expect("paused TypeScript frame");
        assert_eq!(
            frame
                .location
                .as_ref()
                .and_then(|location| location.source_id.as_deref()),
            Some(source.source_id.as_str())
        );
        assert_eq!(
            session
                .source_files()
                .iter()
                .find(|file| file.source_id == source.source_id)
                .map(|file| file.path.as_str()),
            Some("main.ts")
        );
        let scopes = session
            .debugger()
            .get_scopes(frame.id.clone())
            .expect("inspect TypeScript lexical scopes");
        let variables = scopes
            .iter()
            .flat_map(|scope| {
                session
                    .debugger()
                    .get_variables(frame.id.clone(), scope.id.clone())
                    .expect("inspect scope variables")
            })
            .collect::<Vec<_>>();
        assert!(
            variables
                .iter()
                .any(|variable| { variable.name == "answer" && variable.value.preview == "40" }),
            "paused locals: {variables:?}"
        );
        let evaluated = session
            .debugger()
            .evaluate_identifier(frame.id.clone(), "answer".to_owned())
            .expect("evaluate identifier without executing an expression");
        assert_eq!(evaluated.preview, "40");

        session
            .debugger()
            .step_over()
            .expect("step over the current TypeScript statement");
        let deadline = Instant::now() + Duration::from_secs(5);
        let stepped = loop {
            if let Some(DebuggerEvent::Stopped(stopped)) = session
                .debugger()
                .recv_event_timeout(Duration::from_millis(25))
                .expect("read step event")
            {
                break stopped;
            }
            assert!(
                Instant::now() < deadline,
                "step over did not stop at the next TypeScript source location"
            );
        };
        assert_eq!(stepped.reason, "step");
        assert_eq!(
            stepped
                .location
                .as_ref()
                .and_then(|location| location.start)
                .map(|position| position.line),
            Some(3)
        );
        let evaluated = session
            .debugger()
            .evaluate_identifier(frame.id.clone(), "answer".to_owned())
            .expect("inspect updated local after source-level step");
        assert_eq!(evaluated.preview, "42");

        session
            .disconnect(false)
            .expect("detach while paused and allow the debuggee to finish");
        let deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            if let Some(exit) = session.take_exit() {
                break exit;
            }
            assert!(
                Instant::now() < deadline,
                "detached debuggee did not report completion"
            );
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(exit.exit_code, 0, "debuggee exit: {exit:?}");
        session
            .disconnect(false)
            .expect("disconnect is idempotent after natural execution completion");
        std::fs::remove_dir_all(directory).expect("remove temporary workspace");
    }
}
