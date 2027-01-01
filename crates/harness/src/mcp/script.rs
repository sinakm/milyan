//! Runs a script the model wrote, with tool calls as its only way out.
//!
//! The script is JavaScript, run by an interpreter inside the harness
//! process. The interpreter gives a script the language and nothing else:
//! no files, no network, no processes. What it can do beyond computing is
//! call `tool(name, args)`, and each such call goes to the session, which
//! checks it like any other tool call.
//!
//! The interpreter has a memory limit, a stack limit and a time limit, so
//! a script that loops or grows without end is stopped.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Exception, Function, Runtime, Value};
use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;

/// What a script may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Memory of the interpreter.
    pub memory_bytes: usize,
    /// Time from start to end, tool calls included.
    pub time: Duration,
    /// Tool calls.
    pub tool_calls: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_bytes: 64 * 1024 * 1024,
            time: Duration::from_secs(300),
            tool_calls: 200,
        }
    }
}

/// The interpreter's stack. Deep recursion ends as an error of the script.
const STACK_BYTES: usize = 512 * 1024;

/// One tool call a script makes. The script waits for `reply`: the result
/// text, and whether the call failed. Dropping `reply` ends the script.
#[derive(Debug)]
pub struct ToolRequest {
    pub name: String,
    pub arguments: serde_json::Value,
    pub reply: Sender<(String, bool)>,
}

/// How a script ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    /// What the script printed, then what it returned.
    pub output: String,
    /// Why it failed, if it did.
    pub error: Option<String>,
}

/// Defines `tool`, `console` and the function that turns the script's
/// result into text.
const PRELUDE: &str = r#"
globalThis.tool = function (name, args) {
    if (typeof name !== "string") throw new TypeError("tool(name, args): name must be a string");
    return __tool(name, JSON.stringify(args === undefined || args === null ? {} : args));
};
globalThis.__text = function (value) {
    if (typeof value === "string") return value;
    if (value instanceof Error) return String(value);
    const json = JSON.stringify(value);
    return json === undefined ? String(value) : json;
};
globalThis.console = {};
for (const level of ["log", "info", "warn", "error", "debug"]) {
    console[level] = (...values) => __log(values.map(__text).join(" "));
}
globalThis.__show = (value) => (value === undefined ? "" : __text(value));
"#;

fn message(caught: CaughtError<'_>) -> String {
    match caught {
        CaughtError::Exception(exception) => {
            let text = exception.message().unwrap_or_default();
            // The first line of the stack says where in the script.
            let place = exception
                .stack()
                .and_then(|stack| stack.lines().next().map(|line| line.trim().to_string()))
                .filter(|line| !line.is_empty());
            match place {
                Some(place) => format!("{text} ({place})"),
                None => text,
            }
        }
        CaughtError::Value(value) => value
            .as_string()
            .and_then(|text| text.to_string().ok())
            .unwrap_or_else(|| "the script threw a value that is not an error".to_string()),
        CaughtError::Error(error) => error.to_string(),
    }
}

/// Runs `script` to its end. Blocks the thread: call it from a thread that
/// may block. Tool calls leave through `requests`; when its receiver is
/// gone the script is stopped.
pub fn run(script: &str, requests: UnboundedSender<ToolRequest>, limits: Limits) -> Ended {
    let broken = |what: String| Ended {
        output: String::new(),
        error: Some(format!("the interpreter did not start: {what}")),
    };
    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => return broken(error.to_string()),
    };
    runtime.set_memory_limit(limits.memory_bytes);
    runtime.set_max_stack_size(STACK_BYTES);
    let deadline = Instant::now() + limits.time;
    let watched = requests.clone();
    // Asked often while a script computes. `true` stops the script.
    runtime.set_interrupt_handler(Some(Box::new(move || {
        Instant::now() >= deadline || watched.is_closed()
    })));
    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => return broken(error.to_string()),
    };

    let printed = Rc::new(RefCell::new(Vec::<String>::new()));
    let result = context.with(|ctx| -> std::result::Result<String, String> {
        let globals = ctx.globals();
        let log = printed.clone();
        let calls = RefCell::new(0u32);
        let call_tool = move |ctx: Ctx<'_>, name: String, arguments: String| {
            let throw = |text: &str| Err::<String, _>(Exception::throw_message(&ctx, text));
            *calls.borrow_mut() += 1;
            if *calls.borrow() > limits.tool_calls {
                return throw(&format!(
                    "a script may make {} tool calls and this one made more",
                    limits.tool_calls
                ));
            }
            let (reply, answer) = channel();
            let request = ToolRequest {
                name,
                arguments: serde_json::from_str(&arguments).unwrap_or_else(|_| json!({})),
                reply,
            };
            if requests.send(request).is_err() {
                return throw("the session is ending");
            }
            match answer.recv() {
                Ok((content, false)) => Ok(content),
                Ok((content, true)) => throw(&content),
                Err(_) => throw("the session is ending"),
            }
        };
        let setup = || -> rquickjs::Result<()> {
            globals.set("__tool", Function::new(ctx.clone(), call_tool)?)?;
            globals.set(
                "__log",
                Function::new(ctx.clone(), move |text: String| log.borrow_mut().push(text))?,
            )?;
            ctx.eval::<(), _>(PRELUDE)
        };
        setup().catch(&ctx).map_err(message)?;

        // An async function, so that `return` and `await` both work.
        let wrapped = format!("(async function () {{\n{script}\n}})()");
        let run = || -> rquickjs::Result<String> {
            let promise: rquickjs::Promise = ctx.eval(wrapped)?;
            let value: Value = promise.finish()?;
            let show: Function = globals.get("__show")?;
            show.call((value,))
        };
        run().catch(&ctx).map_err(|caught| match caught {
            CaughtError::Error(rquickjs::Error::WouldBlock) => {
                "the script waits for something that never happens".to_string()
            }
            caught => message(caught),
        })
    });

    let mut output = printed.borrow().join("\n");
    match result {
        Ok(returned) => {
            if !returned.is_empty() {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(&returned);
            }
            Ended {
                output,
                error: None,
            }
        }
        Err(error) => {
            let error = if Instant::now() >= deadline {
                format!(
                    "the script was stopped after its {} s",
                    limits.time.as_secs()
                )
            } else {
                error
            };
            Ended {
                output,
                error: Some(error),
            }
        }
    }
}

// ---- a script in a process of its own ----
//
// The interpreter is C code, and a script is text a model wrote, possibly
// steered by something it read. Run inside the harness, a flaw in the
// interpreter would be a flaw in the process that holds the credentials.
// So the harness can start itself a second time, with an empty
// environment, and run the script there. The two talk over the child's
// stdin and stdout, a line of JSON a message:
//
// - harness to child, once: the script and its limits;
// - child to harness: `{"call": {"name", "arguments"}}`, and the harness
//   answers `{"content", "isError"}`;
// - child to harness, last: `{"ended": {"output", "error"}}`.
//
// The harness closes the child's stdin to say that the session is ending.

/// The argument that makes `milyan` run one script and exit.
pub const RUNNER_COMMAND: &str = "script-runner";

/// On macOS a system library puts this one name into the environment of
/// every process that loads it: the user's number and text encoding.
const SET_BY_MACOS: &str = "__CF_USER_TEXT_ENCODING";

/// How long a child may take beyond the script's own time limit, to start
/// and to report, before it is killed.
const CHILD_GRACE: Duration = Duration::from_secs(5);

/// How long a child has to end after it was told that the session is
/// ending.
const CHILD_END: Duration = Duration::from_secs(2);

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Start {
    script: String,
    memory_bytes: usize,
    time_ms: u64,
    tool_calls: u32,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
enum FromChild {
    Call {
        name: String,
        arguments: serde_json::Value,
    },
    Ended {
        output: String,
        error: Option<String>,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Answer {
    content: String,
    is_error: bool,
}

/// The child's side: reads one script from `input`, runs it, and writes
/// its calls and its end to `output`. Call it from a thread that may
/// block and is not a thread of an async runtime.
pub fn run_as_child(
    mut input: impl std::io::BufRead,
    mut output: impl std::io::Write,
) -> std::io::Result<()> {
    let mut send = |message: &FromChild| -> std::io::Result<()> {
        let mut line = serde_json::to_string(message).map_err(std::io::Error::other)?;
        line.push('\n');
        output.write_all(line.as_bytes())?;
        output.flush()
    };
    let refuse = |why: &str| FromChild::Ended {
        output: String::new(),
        error: Some(why.to_string()),
    };
    // The reason this process exists. Started with anything in its
    // environment, it does not run.
    if std::env::vars_os().any(|(name, _)| name != SET_BY_MACOS) {
        return send(&refuse(
            "the script runner was started with an environment and did not run",
        ));
    }
    let mut line = String::new();
    input.read_line(&mut line)?;
    let Ok(start) = serde_json::from_str::<Start>(&line) else {
        return send(&refuse("the script runner did not get a script"));
    };
    let limits = Limits {
        memory_bytes: start.memory_bytes,
        time: Duration::from_millis(start.time_ms),
        tool_calls: start.tool_calls,
    };

    let (requests, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    let script = start.script;
    let running = std::thread::spawn(move || run(&script, requests, limits));
    while let Some(request) = incoming.blocking_recv() {
        send(&FromChild::Call {
            name: request.name,
            arguments: request.arguments,
        })?;
        line.clear();
        let answer = match input.read_line(&mut line) {
            Ok(read) if read > 0 => serde_json::from_str::<Answer>(&line).ok(),
            _ => None,
        };
        match answer {
            Some(answer) => {
                let _ = request.reply.send((answer.content, answer.is_error));
            }
            // No answer: the session is ending.
            None => {
                incoming.close();
                drop(request.reply);
            }
        }
    }
    let ended = running.join().unwrap_or_else(|_| Ended {
        output: String::new(),
        error: Some("the interpreter failed".into()),
    });
    send(&FromChild::Ended {
        output: ended.output,
        error: ended.error,
    })
}

/// What a script in a child process does next.
#[derive(Debug)]
pub enum Step {
    /// It calls a tool and waits for [`ChildScript::answer`].
    Call {
        name: String,
        arguments: serde_json::Value,
    },
    /// It is over.
    Ended(Ended),
}

/// The harness's side of a script that runs in a process of its own. The
/// process is killed when this is dropped.
pub struct ChildScript {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    deadline: tokio::time::Instant,
    limits: Limits,
}

impl ChildScript {
    /// Starts `exe` as a script runner, with no environment, and gives it
    /// the script. `exe` is the harness's own program.
    pub async fn start(
        exe: &std::path::Path,
        script: &str,
        limits: Limits,
    ) -> std::result::Result<Self, String> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let failed = |what: std::io::Error| format!("the script's process did not start: {what}");
        let mut child = tokio::process::Command::new(exe)
            .arg(RUNNER_COMMAND)
            .env_clear()
            .current_dir(std::env::temp_dir())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("the script's process has no pipes".into());
        };
        let start = Start {
            script: script.to_string(),
            memory_bytes: limits.memory_bytes,
            time_ms: u64::try_from(limits.time.as_millis()).unwrap_or(u64::MAX),
            tool_calls: limits.tool_calls,
        };
        let mut line = serde_json::to_string(&start).map_err(|error| error.to_string())?;
        line.push('\n');
        // A process that did not wait for the script shows at the first
        // read, which also says how it ended.
        let _ = stdin.write_all(line.as_bytes()).await;
        let _ = stdin.flush().await;
        Ok(Self {
            child,
            stdin: Some(stdin),
            lines: tokio::io::BufReader::new(stdout).lines(),
            deadline: tokio::time::Instant::now() + limits.time + CHILD_GRACE,
            limits,
        })
    }

    /// Waits for the script's next call, or its end. A process that runs
    /// past its time, breaks off or writes something else has ended, with
    /// an error that says so.
    pub async fn next(&mut self) -> Step {
        let ended = |error: String| {
            Step::Ended(Ended {
                output: String::new(),
                error: Some(error),
            })
        };
        let line = match tokio::time::timeout_at(self.deadline, self.lines.next_line()).await {
            Err(_) => {
                let _ = self.child.start_kill();
                return ended(format!(
                    "the script was stopped after its {} s",
                    self.limits.time.as_secs()
                ));
            }
            Ok(Ok(Some(line))) => line,
            Ok(_) => {
                let status = match self.child.wait().await {
                    Ok(status) => status.to_string(),
                    Err(error) => error.to_string(),
                };
                return ended(format!(
                    "the script's process ended without a result ({status})"
                ));
            }
        };
        match serde_json::from_str::<FromChild>(&line) {
            Ok(FromChild::Call { name, arguments }) => Step::Call { name, arguments },
            Ok(FromChild::Ended { output, error }) => Step::Ended(Ended { output, error }),
            Err(_) => {
                let _ = self.child.start_kill();
                ended("the script's process wrote something that is not a message".into())
            }
        }
    }

    /// Answers the call the script waits on.
    pub async fn answer(&mut self, content: String, is_error: bool) {
        use tokio::io::AsyncWriteExt;
        let Some(stdin) = &mut self.stdin else {
            return;
        };
        let Ok(mut line) = serde_json::to_string(&Answer { content, is_error }) else {
            return;
        };
        line.push('\n');
        // A process that is gone shows at the next read.
        let _ = stdin.write_all(line.as_bytes()).await;
        let _ = stdin.flush().await;
    }

    /// Tells the script that the session is ending: its call fails and it
    /// gets no other. It has a short time to end before it is killed.
    pub fn end(&mut self) {
        self.stdin = None;
        self.deadline = tokio::time::Instant::now() + CHILD_END;
    }
}
