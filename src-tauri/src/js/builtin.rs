//! The `js` bash builtin — the agent's program runner.
//!
//! Programs (`js/*.js|.ts`) are agent-only: the user has no surface for
//! them (no Today section, no run view — `run_program` was removed for
//! exactly that reason), so the one entry point beside the `js {src}`
//! action is this builtin, run from the agent's bash sandbox. It starts
//! the program on a HEADLESS run context (nothing can render, audio
//! follows the no-surface rule as a silent nominal clock) and waits for
//! it to settle — the agent asked for a result, so it gets one:
//! exit 0 + `ok` on success, the failure reason + exit 1 on failure,
//! exit 124 when the timeout tears a runaway run down.
//!
//! A running program occupies the bash worker (commands are serial), so
//! the timeout is a hard cap, not a courtesy: default 600s, max 3600s,
//! override per call. Long-running work belongs in a routine.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bashkit::{async_trait, Builtin, BuiltinContext, ExecResult};

use super::ops::RunMode;
use super::worker::SettleInfo;

/// Poll cadence while waiting for the program to settle, and how long
/// to keep polling after a timeout teardown for the worker's
/// `Abandoned` report before answering anyway.
const POLL: Duration = Duration::from_millis(150);
const TEARDOWN_GRACE: Duration = Duration::from_secs(3);

pub struct JsBuiltin {
    agent_dir: PathBuf,
    state_dir: PathBuf,
    js: Arc<super::Runtime>,
}

impl JsBuiltin {
    /// Register this builtin on a [`bashkit::BashBuilder`].
    pub fn register(
        builder: bashkit::BashBuilder,
        agent_dir: PathBuf,
        state_dir: PathBuf,
        js: Arc<super::Runtime>,
    ) -> bashkit::BashBuilder {
        builder.builtin("js", Box::new(Self { agent_dir, state_dir, js }))
    }
}

#[async_trait]
impl Builtin for JsBuiltin {
    async fn execute(&self, ctx: BuiltinContext<'_>) -> bashkit::Result<ExecResult> {
        let usage = "Usage: js <path> [timeout_secs]\n\
                     \x20 path: sandbox-relative program, e.g. js/cleanup.js (js/*.js or js/*.ts)\n\
                     \x20 timeout_secs: optional, default 600, max 3600\n";

        let src = match ctx.args.first() {
            Some(s) if s == "help" || s == "-h" || s == "--help" => {
                return Ok(ExecResult::ok(usage.to_string()));
            }
            Some(s) => s.clone(),
            None => return Ok(ExecResult::err(usage.to_string(), 2)),
        };
        let timeout_secs = match ctx.args.get(1) {
            None => 600u64,
            Some(s) => match s.parse::<u64>() {
                Ok(v) if (1..=3600).contains(&v) => v,
                _ => {
                    return Ok(ExecResult::err(
                        format!("js: timeout_secs must be 1..=3600, got `{s}`. {usage}"),
                        2,
                    ));
                }
            },
        };

        // Same engine DBs every start path opens; headless mode — the
        // program must not (and cannot) render anything.
        let (sched, econ) = {
            let sched = crate::schedule::open(&self.state_dir.join("schedule.db"));
            let econ = crate::schedule::open(&self.state_dir.join("economy.db"));
            match (sched, econ) {
                (Ok(s), Ok(e)) => (s, e),
                (Err(e), _) | (_, Err(e)) => {
                    return Ok(ExecResult::err(format!("js: engine db: {e}\n"), 1));
                }
            }
        };
        let view = match crate::schedule::start_program(
            &self.agent_dir,
            &self.state_dir,
            &sched,
            &econ,
            &self.js,
            RunMode::Headless,
            &src,
        ) {
            Ok(view) => view,
            Err(e) => return Ok(ExecResult::err(format!("js: {e}\n"), 1)),
        };

        let Some(shared) = self.js.run_shared(&view.run_id) else {
            // start_program just registered it; unreachable barring a
            // same-id race the registry design already prevents.
            return Ok(ExecResult::err(
                format!("js: `{}` settled before it could be watched\n", view.run_id),
                1,
            ));
        };

        // Wait for the settle report, then for a timeout teardown (and
        // briefly for the Abandoned report that follows it).
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            if let Some(info) = shared.settle.lock().unwrap_or_else(|e| e.into_inner()).take() {
                return Ok(settle_result(&view.title, &view.run_id, info));
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(POLL).await;
        }

        let _ = self.js.teardown(&view.run_id);
        let grace_end = Instant::now() + TEARDOWN_GRACE;
        while Instant::now() < grace_end {
            if let Some(info) = shared.settle.lock().unwrap_or_else(|e| e.into_inner()).take() {
                // The teardown's own Abandoned report — still a timeout
                // from the caller's point of view.
                let _ = info;
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        Ok(ExecResult::err(
            format!(
                "js: `{src}` timed out after {timeout_secs}s — the run was torn down\n"
            ),
            124,
        ))
    }

    fn llm_hint(&self) -> Option<&'static str> {
        Some(
            "js: Run a program (js/*.js or js/*.ts) in the app's script runtime and wait \
             for it to settle. Usage: js <path> [timeout_secs] (default 600, max 3600). \
             Programs are agent-only — the user never sees or starts them. Exit 0 on \
             success, the failure reason and exit 1 on failure, exit 124 when the \
             timeout tears the run down. A running program blocks other bash commands: \
             keep programs short; long-running work belongs in a routine.",
        )
    }
}

fn settle_result(title: &str, run_id: &str, info: SettleInfo) -> ExecResult {
    match info.outcome {
        super::worker::SettleOutcome::Success => {
            let mut out = format!("ok: {title} ({run_id})\n");
            for line in &info.lines {
                out.push_str(line);
                out.push('\n');
            }
            ExecResult::ok(out)
        }
        super::worker::SettleOutcome::Failure(reason) => {
            ExecResult::err(format!("js: failed: {reason}\n"), 1)
        }
        // The run was torn down from outside (app shutdown, not our
        // timeout — that path answers 124 above).
        super::worker::SettleOutcome::Abandoned => {
            ExecResult::err(format!("js: `{run_id}` was torn down before settling\n"), 1)
        }
    }
}
