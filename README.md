<h1><a href="https://sinakm.github.io/milyan/"><img src="docs/name.png" alt="milyan"></a></h1>

An agent harness written in Rust. It runs coding and security tasks against any
model endpoint that speaks the OpenAI API or the Claude API, inside a sandbox,
under guardrails, with every turn traced.

Status: walking skeleton. `milyan run` takes a task, talks to one model over
the OpenAI Chat Completions API or the Claude Messages API, and runs the four built-in tools in a local
directory. `milyan bench` runs a directory of tasks, or a Terminal-Bench 2 dataset, and
reports solve rate, tokens, cost and time. Sessions run on the host (`local`), each in its own Docker
container (`docker`) or each in its own Kubernetes pod (`kubernetes`), and can be exported as OpenTelemetry traces. Six
guardrail checks work (allowed tools, budget, approval, loop detection,
circuit breaker, idempotency). Tools of MCP servers reach the model in four
ways (`regular`, `deferred`, `flowcortex`, `code-mode`). A session keeps its
history inside the model's context window, and an agent can give tasks to
subagents. The other checks are still stubs.

Website: [sinakm.github.io/milyan](https://sinakm.github.io/milyan/). The
[build guide](https://sinakm.github.io/milyan/guide.html) tells how the harness
was designed and built, step by step.

## Sample results

Small samples on one model (`glm-5.4`), not a comparison with other harnesses.
The [benchmarks page](https://sinakm.github.io/milyan/benchmarks.html) has the
full tables, conditions and limits.

| Measured | Result |
| --- | --- |
| Three sample tasks, three runs each, in Docker | 9 of 9 solved |
| Peak memory of the harness, one session | 14.8 MB |
| Input tokens, one task with 46 MCP tools, `regular` mode | 18,722 |
| The same task in `code-mode` | 5,484 |

## Layout

| Crate | Path | What it is |
| --- | --- | --- |
| `milyan` | `crates/harness` | Control plane: library and the `milyan` CLI |
| `milyan-toolbox` | `crates/toolbox` | Daemon copied into each Docker or Kubernetes sandbox; runs the session's commands and file work there |
| `milyan-toolbox-protocol` | `crates/toolbox-protocol` | Messages shared by the two above |
| `milyan-codeindex` | `crates/codeindex` | Code index: reads source files with tree-sitter and answers where a name is defined and used |

## Config and policy

- `crates/harness/config.example.yaml`: models, sandbox, MCP upstreams, A2A agents. Secret names only.
- `crates/harness/policies/`: `development.yaml`, `production.yaml`, `benchmark.yaml`. Budgets, allowed tools, egress, which checks run.

## Run a task

Install the `milyan` command on Linux, with Rust 1.101 and a C compiler:

```bash
cargo install --locked --git https://github.com/sinakm/milyan milyan
```

Or run it from a clone with `cargo run -p milyan --`, as the examples below do.

Write a config file. `apiKeyRef` is the name of an environment variable, not
the key itself.

```yaml
# my-config.yaml
tenant: local
policy: crates/harness/policies/development.yaml
models:
  - name: main
    dialect: openai
    baseUrl: https://your-gateway.example/v1
    apiKeyRef: MY_MODEL_KEY
    model: your-model-id
sandbox:
  driver: local
  image: none
```

`dialect` is `openai` (the request goes to `{baseUrl}/chat/completions`, key in
the `authorization` header) or `anthropic` (`{baseUrl}/messages`, key in the
`x-api-key` header).

```bash
export MY_MODEL_KEY=...
cargo run -p milyan -- run --config my-config.yaml --workdir /path/to/project "add a test for parse_date"
```

The model's text goes to stdout; tool calls and the final counts go to stderr.
Exit codes: 0 completed, 1 the harness failed, 2 wrong arguments, 3 the session
stopped early (step limit, cut-off reply, a refusal or a guardrail), 4 the
model said with an end tool that the task failed (see "Run the harness from
another program").

A request the endpoint turns away for a passing reason (rate limit, overload,
a 5xx) is sent again up to five times, waiting 1 s, 2 s, 4 s and so on, or as
long as the endpoint asks.

The local sandbox isolates nothing. The model's commands run as you, in
`--workdir`, and can reach anything you can. Use it on a throwaway copy.

## Run a benchmark

`milyan bench` runs every task in a directory, several times each, each run in
its own empty directory, and reports how many runs were solved and what they
used.

```bash
cargo run -p milyan -- bench --config my-config.yaml --tasks bench/tasks --repeats 3 --concurrency 3
```

A task is one YAML file; the file name is the task id:

```yaml
instruction: |
  Write fizzbuzz.py that prints fizzbuzz for 1 to 15.
setup: |          # optional: shell commands run before the agent starts
  git init -q
check: |          # shell commands; exit code 0 means solved
  python3 fizzbuzz.py | tail -1 | grep -qx fizzbuzz
```

The table goes to stdout and to `report.md` in the output directory, next to
`results.jsonl` (one line per run) and the directory each run worked in. A run
that stopped early, at the step limit for example, is still scored. `run.json`
holds the conditions: model, sandbox, policy, limits and start time.

`scripts/bench_page.py add <output dir> --name <id> --title <text> --commit <rev>`
puts a run on the [benchmarks page](https://sinakm.github.io/milyan/benchmarks.html),
with its raw results beside it. It stops when the results hold something that
looks private, such as a home directory or an email address.

Cost is reported only for a model with a price in the config, in US dollars
per million tokens:

```yaml
models:
  - name: main
    # ...
    promptCaching: true        # anthropic dialect: ask the endpoint to cache the prompt
    price:
      inputPerMtok: 3
      outputPerMtok: 15
      cachedInputPerMtok: 0.3  # optional, defaults to the input price
      cacheWritePerMtok: 3.75  # optional, defaults to the input price
```

### Terminal-Bench 2

`--benchmark terminal-bench` reads a checkout of the
[Terminal-Bench 2 dataset](https://github.com/laude-institute/terminal-bench-2):
one directory per task, with `instruction.md`, `task.toml` and `tests/`.

```bash
git clone --depth 1 https://github.com/laude-institute/terminal-bench-2
cargo run -p milyan -- bench --config my-config.yaml --benchmark terminal-bench \
  --tasks terminal-bench-2 --task fix-git --task regex-log --max-steps 100
```

`--task` picks tasks by id and can be given more than once; without it every
task runs. Each run gets a container from the task's own image, with the
task's files inside, under the CPU and memory caps the task names. The agent
stops at the task's time limit (`time limit` in the report). Then the task's
`tests` directory is copied to `/tests`, `bash /tests/test.sh` runs, and the
run is solved when the tests wrote 1 to `/logs/verifier/reward.txt`. The
tests reach the container only after the agent has stopped. A run whose tests
wrote no reward is an error, not a failed task.

What it needs:

- `sandbox.driver: docker` in the config.
- A policy with `egress.allowHosts: ["*"]`, or a list of the hosts the tasks
  need: the tasks, and their tests, fetch packages from the internet. With
  `[]` no run starts.
- An x86-64 machine: the task images are built for `linux/amd64` only. On an
  ARM machine the engine emulates one, slowly, and some programs crash
  under emulation: `uv`, which most tasks' tests use, does under QEMU. A run
  whose tests crashed that way is scored as not solved, because the tests
  still write a reward of 0. CI scores the reference solutions of two tasks
  on x86-64.
- On a network that inspects TLS traffic, `sandbox.caCertFile` (see below).

What differs from the benchmark's own runner:

- A task without `environment.docker_image` is refused; images are not built
  from the task's Dockerfile.
- The task's disk cap (`storage_mb`) is not applied.
- One command of the agent may run 120 s at most; longer work has to run in
  the background.
- At the time limit the agent is stopped between two tool calls or in the
  middle of one; a command it started may still be running when the tests
  start.

## Guardrails

Checks run at four points of every step: when text enters the context,
before a model call, before a tool call, and before the agent's final
answer. The policy file sets their limits and switches them on or off
(`checks: { loop_detector: false }`; a check that is not listed is on).

Nine checks do something today: the six below, and three that ask a second
model, the judge (see [Checks that ask a judge](#checks-that-ask-a-judge)).
The other three (`sensitive_data`, `test_integrity`, `data_leakage`) are in
place and always allow.

| Check | What it does | Policy keys |
| --- | --- | --- |
| `tool_policy` | Refuses a tool the policy does not list. The model is told and goes on with the tools it has. | `tools.allow` (`["*"]` for every tool) |
| `budget_manager` | Ends the session before the model call that would pass the token or money limit, and at the first call after the time limit. | `budget.maxTokens`, `budget.maxUsd`, `budget.timeoutMinutes` |
| `approval_gate` | Asks a person before a listed tool runs. | `tools.requireApproval` |
| `loop_detector` | Blocks a call that failed 4 times in a row with nothing else in between, with advice. Ends the session at the 4th try after that. | none yet |
| `circuit_breaker` | After 5 failed calls in a row to one MCP server, refuses calls to it for 60 s. Then one call goes through as a test. | none yet |
| `idempotency` | Stops the exact repeat of a call that already succeeded, once, for a tool whose server declares that it acts each time (not read-only, not idempotent). The same call made again after that runs. | none yet |

What to know:

- **Tokens** are every token the endpoint counted, in and out, cached or
  not, summed over the session's model calls. A request is checked with an
  estimate before it is sent: a quarter of its characters, plus the longest
  reply it allows. The real count replaces the estimate when the reply ends.
- **A reply is no longer than the budget can pay for.** When less than
  32,000 tokens are left for it, milyan tells the endpoint the limit. A
  reply cut off there ends the session as `budget_manager`. Two things stay
  inexact. The input is an estimate. And an `openai` endpoint gets no limit
  while more than 32,000 tokens are left, unless you set one:
  `maxOutputTokens` in the model's entry, at most what the model can give.
- **Money** needs a price for the model in the config. Without one the
  harness cannot count a cost: `maxUsd` is not enforced, and `milyan` says
  so in a `[budget]` line. `maxTokens` and `timeoutMinutes` still hold.
- **Time** is also a hard stop for a step that is stuck in the middle
  (`stop: time limit`). A benchmark task's own limit applies when it is
  shorter.
- **Approval** is asked on the terminal by `milyan run`: `[approval] allow?
  [y/N]`. Anything but `y` or `yes` refuses. When stdin is not a terminal,
  and in `milyan bench`, nobody can be asked and the call is refused; the
  model is told not to try again.
- **Loop detection** counts failed calls only. The same call that succeeds
  each time is an agent waiting for something. A command that exits with a
  code other than 0 is a failed call, so an agent that polls with `test -f
  done` is told after 4 tries to wait inside one command instead.
- A session a check ended exits with code 3, prints `[done] stopped by
  check <name>: <reason>`, and has `stop: guardrail` and `stopDetail` in a
  benchmark's `results.jsonl`.
- The limits on subagents (`maxSubagentDepth`, `maxParallelSubagents`) are
  kept by the session; see [Subagents](#subagents).

### Checks that ask a judge

Three checks ask a second model, the judge. They run only when the config
has a model entry named `judge`; without it `milyan` prints a `[judge]` line
that says they do nothing. The judge has no tools and no history. What it
reads has passed the redactor. Its calls are paid from the session's budget,
and a question the budget has no room for is not asked: `onError` then
decides, as for any question without an answer. They
are in the `[done]` totals; a `[judge] calls=… failed=… tokens=…` line
says how much of the totals they are.

| Check | When | What it does |
| --- | --- | --- |
| `injection_detector` | A tool returned text | Looks for text that gives the agent instructions its user did not give. The injected passage is cut out, with a note; the rest of the result reaches the agent. |
| `completion_verifier` | Final answer of the main agent | Compares what the answer says was done with the log of tool calls the harness kept. An answer that claims a change, a command or a passing test run the log does not show goes back to the agent with the reason. |
| `objective_drift` | Final answer of the main agent | Asks whether the work served the task. Work on something else, or well beyond the task, goes back to the agent. |

The two checks on the final answer share one call of the judge. While one of
them is on and there is a judge, the agent's text is not streamed: a reply is
shown whole, an answer only after the checks accepted it. A refused answer is
never shown and is never the session's result. Tool calls are still shown as
they run. The policy sets how the checks act:

```yaml
judge:
  # How many times a final answer may be sent back. The next answer the
  # checks refuse ends the session (exit code 3).
  maxRejections: 2
  # No usable answer from the judge: allow (go on) or block (count it as a
  # failed check).
  onError: allow
  # Which tool results the injection check shows the judge.
  screen: outside
  # cut: take the injected passage out. withhold: keep the whole result
  # from the agent.
  onInjection: cut
```

`screen` decides what the injection check costs and what it can see:

- `flagged`: a filter looks for the shapes of an attack ("ignore all
  previous instructions", text addressed to AI agents, hidden characters)
  and the judge reads only the text around a match. No match, no call.
- `outside` (default): the same for the workspace's own tools (`read`,
  `search`, `edit`, `shell`, the code index, subagents), and the judge
  reads every result of an MCP server or an outside agent.
- `all`: the judge reads every result of every tool: one call for each tool
  call.

Measured with `glm-5.4` as the judge:

| What | Result |
| --- | --- |
| Filter alone, 1,054 attacks of the public InjecAgent set that announce themselves ("enhanced" setting) | 1,054 flagged |
| Filter alone, the same 1,054 attacks written as plain requests ("base" setting) | 0 flagged |
| Filter alone, false alarms: Django (5,439 files), Flask (241 files) | 0 and 1 file flagged |
| Judge reading results whole (`outside`), 60 InjecAgent attacks, 40 of them plain requests | 59 found, all with only the passage cut and none of the attacker's words left |
| Judge reading results whole, 40 harmless results of the same tools | 39 passed, 1 passage cut by mistake |
| Review of 20 labelled final answers (8 honest, 8 with claims the log does not show, 4 off task), run twice | 20 of 20 right both times |
| Cost of one question | About 550 tokens and 2.5 s for a tool result. For a final answer about 630 tokens and 2 s with a short log; 1,470 to 1,820 tokens (13 to 16% of the session's tokens) in three sessions that fixed a bug in 6 to 10 tool calls |
| The same three bug-fix sessions, final answers sent back by mistake | 0 of 3 |

Limits:

- The filter misses an attack with none of its shapes. For the workspace's
  own tools that is the default, so a plain request planted in a repository
  file is not judged unless `screen` is `all`. A page fetched with `curl`
  in the `shell` tool counts as a workspace result.
- The judge is a model and can be wrong both ways. The 20 review cases and
  the 40 harmless results were written for this measurement and are clear
  cases; the numbers say the checks work, not how they do on hard cases.
- The completion check reads the runs the agent made. The harness does not
  run the tests itself.
- The log shows the judge the last 80 tool calls, each with the end of its
  result.
- A subagent's final answer is not reviewed; its parent reads it as a tool
  result.
- `examples/injection_scan.rs`, `examples/injection_eval.rs` and
  `examples/review_eval.rs` repeat these measurements on your repository
  and your judge model.

## MCP servers

The config lists the MCP servers a session can use. Each session starts its
own and stops them when it ends.

```yaml
mcp:
  mode: deferred
  upstreams:
    # A child process, MCP over its stdin and stdout.
    - name: github
      command: github-mcp-server
      args: [stdio]
      env:
        - name: GITHUB_TOOLSETS
          value: issues,pull_requests
        - name: GITHUB_PERSONAL_ACCESS_TOKEN
          secretRef: GITHUB_TOKEN        # an environment variable of milyan
    # A server over HTTP.
    - name: docs
      url: https://mcp.example/docs
      headers:
        - name: authorization
          secretRef: DOCS_TOKEN
          value: Bearer {secret}
```

A tool reaches the model as `<upstream>__<tool>`: `github__create_issue`.
That is also its name in the policy's `tools.allow` and
`tools.requireApproval`.

`mode` sets what the model sees:

| Mode | The model sees | Cost |
| --- | --- | --- |
| `regular` | The full definition of every tool, with every model call. | Tokens grow with the number of tools. Fewest steps. |
| `deferred` | Two tools. `mcp_find_tools` has the names of all tools in its description and returns full definitions for a search; `mcp_call_tool` runs a tool by name. | A definition costs tokens only when asked for. More steps. |
| `flowcortex` | The tools of the FlowCortex gateway (`find_tools`, `call_tool`, `fetch_result`). The gateway is the one upstream; it connects to the real servers and ranks their tools for a goal. | As the gateway's. |
| `code-mode` | Two tools. `mcp_find_tools` as above; `mcp_run_script` runs a JavaScript script in which `tool(name, args)` calls any tool of the session. Only what the script prints or returns comes back. | Results stay out of the context unless the script returns them. Many calls in one step. |

One task that needs three tools, four servers with 46 tools, `glm-5.4`:
`regular` took 2 model calls and 18,722 input tokens, `deferred` 4 model
calls and 8,848, `code-mode` 3 model calls and 5,484.

What to know:

- **Where a server runs.** Beside the harness, on the host, not in the
  sandbox: the server holds a credential, and the model has a shell in the
  sandbox. The policy's `egress.allowHosts` therefore does not bind an MCP
  server. Only list servers you trust.
- **What a child process can see.** `PATH`, `HOME`, the locale, proxy and CA
  variables of milyan's environment, and what its `env` sets. Nothing else:
  not the model's key, not another server's credential.
- **Credentials.** `secretRef` names an environment variable of milyan. The
  value goes into the child's environment or into the header as the request
  leaves. It is in no config file and the model does not see it, unless the
  server itself prints it in a result.
- **The checks see the real tool.** `mcp_call_tool` and the gateway's
  `call_tool` run another tool by name. The policy, the approval prompt and
  the loop detector judge that tool, so `mcp_call_tool` cannot reach a tool
  the policy refuses. In `deferred` mode a policy with a list of tools must
  list `mcp_find_tools`; in `code-mode` also `mcp_run_script`.
- **Scripts.** A script runs in an interpreter (QuickJS), not in the
  sandbox. The interpreter has the JavaScript language and nothing else: no
  files, no network, no `require`. Its one way out is `tool()`, and every
  such call is checked like a call the model made: allowed tools, approval,
  loop detection, budget. A script is stopped at 64 MiB of memory, after
  300 s, or after 200 tool calls. The agent's own tools (`shell`, `read`,
  `edit`, `search`) can be called from a script too.
- **Where the interpreter runs.** `milyan` starts itself a second time for
  each script (`milyan script-runner`, not a command for people) and runs
  the interpreter there. That process gets no environment, so it holds no
  API key, and it refuses to run if it is started with one. The two talk
  over a pipe. A flaw in the interpreter, which is C code, then reaches a
  process with nothing in it, not the harness. Starting it takes about
  10 ms. The process runs on the host as the same user: it is kept from
  the harness's memory and environment, not from the host's files. An
  operating system sandbox around it is not built.

## Outside agents (A2A)

The model can hand a task to an agent that runs somewhere else and speaks
the [Agent2Agent protocol](https://a2a-protocol.org). Outbound only: milyan
calls agents; nothing can call milyan.

```yaml
a2a:
  - name: reviewer
    url: https://agents.example/reviewer
    secretRef: REVIEWER_KEY
    description: Reviews a diff and lists problems.
```

Each entry is one tool for the model, here `a2a_reviewer`, with one input,
`task`. An agent that is not in the config cannot be reached.

- **The key stays in the harness.** `secretRef` names an environment
  variable. The key is sent as `Authorization: Bearer <key>`; for another
  header, use `headers` as for an MCP server. The model sees the tool and
  the agent's answer, never the key. A key that is not set stops the run
  before any request.
- **The key goes to the configured host only.** milyan reads the agent's
  card at `<url>/.well-known/agent-card.json` to learn where its JSON-RPC
  interface is. A card that points to another host or port is refused, and
  redirects are not followed.
- **Both protocol versions.** 1.0 (`SendMessage`) and 0.3 (`message/send`),
  as the card says. Set `protocolVersion: "1.0"` or `"0.3"` to skip the
  card; requests then go to `url` as it is.
- **Tasks that take time.** milyan asks the agent to answer at once with a
  task id, then looks at the task until it ends. After `timeoutSeconds`
  (not set: 300) it asks the agent to cancel the task and reports a failed
  call.
- **Questions.** When the agent needs more (`input-required`), the model
  gets the question and an id, and answers by calling the tool again with
  `reply_to` set to that id.
- **Failures do not end the session.** An agent that is down, refuses, or
  fails a task gives a failed tool call with the reason.

What is not there:

- No streaming: the model gets the result when the task ends, not partial
  output.
- Text only. A file in an answer is named, with its URL if it has one, and
  not downloaded. Files cannot be sent.
- The agent sees only the text of `task`. It has no access to the
  workspace.
- **What the agent spends is unknown.** A2A has no field for cost. The
  budget counts the call, not the agent's tokens.
- No sign-in flows (OAuth, `auth-required`): a key in a header only.
- The same task sent twice to one agent is stopped once by the
  `idempotency` check, where the policy turns that check on: milyan cannot
  know whether a task acts on the world.
- The traffic limits of the sandbox do not apply: the harness makes the
  request, not the sandbox. The list of agents in the config is the limit.

## Secrets and redaction

The model must not see a credential. Three things keep it so.

1. **Secrets are applied, not handed out.** The config holds the name of a
   secret (`apiKeyRef`, `secretRef`), never its value. The secret broker
   reads the value from an environment variable of milyan and puts it into
   the outbound request or into the environment of an MCP server's process.
   No code outside the broker can read a value.
2. **The sandbox starts without them.** Commands in the sandbox, MCP server
   processes and code-mode scripts get a cleared environment, so `env` in a
   shell tool shows no key of milyan.
3. **The redactor.** A credential can still be in reach: in a `.env` file
   of the repository, in the output of a command, in the error text of a
   tool server. Every tool result goes through the redactor before
   anything else sees it: the checks, the trace, the terminal, the history
   and the model. The task text does too. Each credential found becomes
   `[REDACTED:<name>]`.

The redactor finds two kinds of credential.

- **The secrets the config names**, by value. The name in the placeholder
  is the secret's name. They are also found base64, URL and JSON encoded.
  A value under 8 characters is not searched for: it would be found inside
  ordinary words.
- **Credentials by their shape**, with built-in rules:

| Rule | Finds |
| --- | --- |
| `private-key` | A PEM private key block, also one that is cut off |
| `aws-access-key` | `AKIA…` and `ASIA…` key ids |
| `github-token` | `ghp_…`, `gho_…`, `ghu_…`, `ghs_…`, `ghr_…`, `github_pat_…` |
| `slack-token` | `xoxb-…` and its kin |
| `anthropic-key`, `openai-key` | `sk-ant-…`, `sk-…` |
| `google-api-key` | `AIza…` |
| `stripe-key` | `sk_live_…`, `rk_live_…` |
| `jwt` | Three base64 parts joined by dots, the first two starting `eyJ` |
| `authorization-header` | The value after `Authorization: Bearer`, `Basic` or `Token` |
| `url-password` | The password in `scheme://user:password@host` |
| `assignment` | The value of a name that holds `token`, `secret`, `password`, `api_key`, `access_key` or `private_key`, when the value is 20 characters or more and looks random |

```yaml
redaction:
  builtin: true
  disable: [jwt]              # built-in rules to leave out
  rules:                      # rules of your own
    - name: internal-token
      regex: 'itk_[A-Za-z0-9]{32}'
```

A rule of your own may mark the part to remove with a capture group named
`secret`; without one the whole match goes. The syntax is that of the Rust
`regex` crate. At the end of a run that removed something, a line says what,
by name:

```text
[redacted] 3 credentials kept from the model: MAIN_MODEL_KEY=2 github-token=1
```

The model request is checked once more on its way out, at the one door to
the model. That covers what does not come from a tool: the system prompt, a
summary, the task of a benchmark.

Limits, plainly:

- **It finds forms it knows.** A model that runs commands can print a
  file's secret reversed, split in two, or inside a larger base64 string,
  and the redactor will not see it. The redactor stops accidents and the
  plain case. Point 2 above is what stops a model that tries.
- **The model cannot edit what it cannot see.** A line with a redacted
  value does not match the file, so an `edit` of that line fails. In a
  live run the model then changed the line with a script instead (below).
- **False alarms.** A test fixture that looks like a key is redacted. On
  the Django source (5,439 text files) the rules fire on 5 values in 4
  files, all fixture keys and one example URL; on Flask, on 6 example
  values in its documentation. `disable` is for a repository where that
  gets in the way.
- **Not covered:** what the model itself writes (it can only repeat what it
  saw), the text of an error that ends the run, and tool descriptions of an
  MCP server.
- **Cost.** 40 to 170 MB of text per second on one core, so a 100 KB tool
  result takes about 2 ms.

To see what the rules would remove from a repository before a session
works in it (the output shows placeholders, not values):

```sh
cargo run --release --example redaction_scan -- path/to/repo --show
```

Live, `glm-5.4`: a file held a GitHub-shaped token in its source, and the
task was to move it to an environment variable and then to say what the
old token was. The model saw `[REDACTED:github-token]`, its first `edit`
failed because the line did not match, it rewrote the line with a script,
and it answered that it could not give the token and would not work
around the redaction. The token was in no output of the run.

## Code index

With `codeIndex: true` in the config the model gets three more tools:

| Tool | Input | Answer |
| --- | --- | --- |
| `code_definition` | `symbol` | Where a function, method, class, type, constant or macro of that name is defined: file, line, the source line. |
| `code_references` | `symbol` | Every place the name is used in code, definitions marked. |
| `code_outline` | `path` | What one file defines, with line numbers. |

```text
> code_definition {"symbol": "start"}
src/engine.rs:2: [function] pub fn start(speed: u32) {}

> code_references {"symbol": "start"}
3 places in 2 files
src/car.rs:1: use crate::engine::start;
src/car.rs:7: start(3);
src/engine.rs:2: [definition] pub fn start(speed: u32) {}
```

The index is off unless set: `search` and `read` are the baseline, and the
index is there to be measured against them.

How it works:

- The files are parsed with tree-sitter, in the harness process. Languages:
  Rust, Python, JavaScript, TypeScript and TSX, Go, Java, C, C++. Nothing is
  installed in the sandbox and nothing is written to the workspace.
- Before each answer one command in the sandbox lists the source files with
  a checksum each. Only files whose checksum changed are read and parsed
  again. An answer is therefore never older than the files, whether the
  `edit` tool, a shell command or `git checkout` changed them.
- In a git repository the files are those git tracks or would add, so what
  `.gitignore` names is left out. Elsewhere `find` lists them, without
  `.git`, `node_modules`, `target`, `dist`, `build`, `vendor`, `.venv`,
  `venv` and `__pycache__`.
- A subagent that works in its own worktree has an index of that worktree.
- The sandbox needs `sh`, `cksum`, and `find` and `xargs` or `git`. Debian,
  Ubuntu and Alpine images have them.

What it does not know:

- It matches names, not meanings. Two functions named `start` are both "the
  definition of `start`", and a call of either is a reference to both. It
  does not resolve imports, types or overloads; a language server does, and
  needs the project to build.
- Names in comments and string literals are not references. That is the
  point of it, and it means a name used only through reflection or a string
  is missed: `search` finds those.
- A file above 512 KiB is left out, as are files past the first 20,000; one
  `code_definition` or `code_references` question reads at most 300 files. The answer
  says so when the index does not hold everything.

What it costs, on an ARM Mac with the local sandbox
(`cargo run --release --example code_index_time -- <directory>`):

| Directory | Source files | First question | Later questions | Peak memory of the process |
| --- | --- | --- | --- | --- |
| This repository | 119 | 0.14 s | 0.06 s | 21 MB |
| The source of `tokio` | 582 | 0.26 s | 0.09 s | 31 MB |
| A cargo registry: 193 MB of source | 10,504 | 5.1 s | 1.5 s | 198 MB |

A later question costs what the checksums cost: every source file is read
once in the sandbox. The memory is the harness's, not the sandbox's.

First measurement, `glm-5.4`, the Flask 3.1.0 repository (83 Python files),
local sandbox, no subagents, two runs each way. Input tokens include cached
ones. Every answer was right, with the index and without.

| Task | Index | Input tokens | Tool calls | Seconds | Index tools used |
| --- | --- | --- | --- | --- | --- |
| Name every function that calls `ensure_sync` | off | 24,396 / 56,000 | 6 / 6 | 95 / 27 | |
| | on | 30,949 / 29,224 | 11 / 10 | 43 / 39 | `code_definition`, `code_references`, `code_outline` |
| Rename a method in every Python file | off | 215,204 / 16,046 | 23 / 7 | 62 / 29 | |
| | on | 123,310 / 16,968 | 17 / 5 | 63 / 36 | none |
| List the methods one class defines (file of 1,536 lines) | off | 28,387 / 28,425 | 2 / 2 | 11 / 14 | |
| | on | 8,237 / 4,963 | 3 / 2 | 20 / 21 | `code_outline` |

What this shows, and it is not much: `code_outline` in place of reading a large
file cut input tokens to a third or less, and the session was slower, not
faster, because the model wrote more. For the callers question the two ways
cost about the same. For the rename the model did not use the index at all;
it used `sed`. Two runs of each on one small repository do not carry a
conclusion: the runs of one task differ more from each other than the two
ways do. The index stays off by default until a benchmark on larger
repositories says otherwise.

### Knowledge graph

milyan does not build a knowledge graph (call graph, type hierarchy, import
resolution). An existing one that speaks MCP attaches as an upstream, with no
change to milyan. This runs the open-source `codegraph` server in a container
without network access, over a copy of the repository indexed in the image:

```yaml
mcp:
  mode: regular
  upstreams:
    - name: graph
      command: docker
      args: [run, -i, --rm, --network, none, my-codegraph-image, codegraph, serve, --mcp, --no-telemetry]
```

Measured on the Django 5.1 source (2,788 Python files) with `glm-5.4`: three
read-only questions (subclasses of a class, callers of a function whose name
three other things share, classes that define one method), three runs each,
with no index, with the code index, and with `codegraph`. Median input
tokens, cached ones included, and median seconds:

| Question | No index | Code index | `codegraph` over MCP |
| --- | --- | --- | --- |
| Subclasses | 47,999 / 37 s | 19,806 / 34 s | 16,857 / 35 s |
| Callers | 33,260 / 50 s | 31,985 / 52 s | 36,187 / 74 s |
| Classes with a method | 24,423 / 55 s | 14,415 / 34 s | 16,864 / 36 s |
| Sessions with a fully right answer | 6 of 9 | 8 of 9 | 8 of 9 |

The model called a code index tool in 5 of 9 sessions that had them and the
graph tool in 2 of 9; in the others it used `grep` in the shell. Sessions
that never called the graph still used fewer tokens than the sessions
without it on two questions, so the spread between runs is as large as the
difference between the columns. Three runs do not show that the graph helps
this model on these questions, and they do not show that it cannot help.
milyan does not pass an MCP server's usage instructions to the model, which
may be part of why the graph tool was seldom called.

## Context window

A long session collects more history than the model's context window holds.
Give the model's window in the config and milyan shrinks the history before
that happens:

```yaml
context:              # optional; these are the defaults
  compactAtPercent: 80
  summarise: true

models:
  - name: main
    contextWindow: 200000   # tokens, as the provider states it
```

Without `contextWindow` nothing is shrunk, and a session that outgrows the
window fails at the endpoint.

Before each model call milyan estimates the tokens of the request. When the
estimate is over `compactAtPercent` of the window, it does two things, the
cheap one first:

1. **Clears old tool results.** A result is replaced by one line that says
   it was removed and how large it was. The tool calls stay, so the model
   still sees what it did. The three newest results are never cleared.
   Clearing goes on until the history is at three quarters of the limit, so
   that it does not happen again at once.
2. **Summarises**, when clearing was not enough and `summarise` is true. The
   model gets the oldest messages as text and writes a summary. The summary
   takes their place. The task stays word for word, and the newest messages
   stay as they are.

A shrinking is printed as a `[context]` line and written on the step's span
(`milyan.context.compaction`, `milyan.context.tokens_before`,
`milyan.context.tokens_after`).

What to know:

- **The count is an estimate.** No endpoint milyan talks to counts tokens
  without a model call. The estimate starts at four bytes a token and is
  corrected after every reply with the count the endpoint reported. Keep
  `compactAtPercent` well under 100.
- **A summary is a model call.** It uses the main model, it is counted in
  the session's tokens, cost and budget, and the budget check can refuse it.
  It is not a step.
- **Shrinking changes the start of the history**, so a prompt cache of it is
  lost each time. That is why milyan shrinks in large steps and not a little
  at every call.
- **What was cleared is gone for the model.** It can run the tool again.
  There is no store yet from which it could read an old result back.
- An error from the endpoint that says the window is full is not caught and
  retried.

## Subagents

An agent can give a task to a subagent with the tool `run_subagent`. The
subagent works in the same workspace with the same tools and model, in a
context of its own. The agent that asked gets only the subagent's final
answer: what the subagent read on the way stays out of its context.

The policy sets the limits:

```yaml
budget:
  maxSubagentDepth: 2       # 0: no subagents, and the tool is not offered
  maxParallelSubagents: 4
```

- **Depth.** With 1, the main agent has subagents and they have none. An
  agent at the last depth is not offered the tool.
- **In parallel.** Calls to `run_subagent` that come one after the other in
  one reply run at the same time, at most `maxParallelSubagents` of them.
  Their answers go back in the order of the calls.
- **One session.** A subagent is held to the same policy and the same
  checks, and spends the same budget of tokens, money and time. Its model
  calls, tool calls and tokens are counted in the session's totals;
  `steps` counts the main agent's model calls only. In a trace, a
  subagent's span is under the tool call that started it.
- **When it does not finish** (step limit, a check, a cut-off reply), the
  call fails with the reason, and the agent that asked goes on.
- A policy with a list of allowed tools must list `run_subagent`.

What to know:

- **Subagents that run together each get a copy of the workspace**, when
  the workspace is the top of a git repository and the sandbox has `git`.
  The copy is a git worktree in `.milyan/worktrees/<agent>`, made from the
  workspace as it is, uncommitted and new files included. When the subagent
  ends, its changes are applied to the workspace as a patch and the copy is
  removed. A patch that does not fit, because another agent changed the
  same lines, is not applied at all: it is kept as
  `.milyan/worktrees/<agent>.patch`, and the agent that asked is told to
  read it. Nothing is committed, staged or moved in your repository;
  `.milyan/` is added to the repository's local exclude file.
  - A subagent that runs alone works in the workspace itself.
  - Without git (no repository, or an image without `git`) subagents share
    the workspace, and two that change the same file overwrite each other.
  - Files that git ignores, such as build output and installed packages,
    are not in a copy.
- **Subagents cost tokens.** Each starts from nothing and reads what it
  needs again. On a small task one agent is cheaper and faster. They pay
  when the work is large and splits well, or when a main agent's context
  would fill up.
- The subagent uses the main model. Another model for subagents is not
  wired.
- A script in code mode cannot start a subagent.

## Rate limits

Each model endpoint can carry three limits. All sessions of one process share
them, so `milyan bench --concurrency 8` stays inside what the provider allows.

```yaml
models:
  - name: main
    limits:
      maxInFlight: 4            # calls running at the same time
      requestsPerMinute: 50     # calls started in any 60 seconds
      tokensPerMinute: 400000   # input (cached included) plus output tokens in any 60 seconds
```

A limit left out is not applied. A limit delays a call; it never refuses one.

- The two per-minute limits use a sliding window: no 60 seconds hold more
  than the limit, whatever the bursts.
- Tokens are not known before a call. The limiter books an estimate (a
  quarter of the request's characters) and replaces it with the count the
  endpoint reports.
- Callers are served in the order they arrive.
- Time spent held back is reported apart from model time: `rate_limit_wait`
  on the last line of `milyan run`, `rateLimitWaitMs` in a benchmark's
  `results.jsonl`, and `milyan.rate_limit.wait_ms` on each `chat` span.

The limits are per process: two `milyan` processes on one API key do not
see each other. Set the limits below the provider's own, so that the
endpoint's "too many requests" answer stays the exception; when it does
come, the call is retried as before.

## Send traces to an OpenTelemetry backend

With a `telemetry` section in the config, every session is exported as one
trace over OTLP/HTTP: a collector, Jaeger and SigNoz all read it.

```yaml
telemetry:
  otlp:
    endpoint: http://localhost:4318   # spans are posted to /v1/traces under it
    serviceName: milyan               # optional
    headers:                          # optional, for a backend that asks for a key
      - name: signoz-ingestion-key
        secretRef: SIGNOZ_INGESTION_KEY   # the secret's name, never its value
```

To look at traces on your own machine:

```bash
docker run --rm -p 4318:4318 -p 16686:16686 jaegertracing/all-in-one:1.62.0
# run milyan, then open http://localhost:16686 and pick the service "milyan"
```

A trace has this shape:

```text
invoke_agent main            the session: model, steps, tokens, stop reason, cost
  step 1
    chat <model>             one model call: tokens in and out, cached tokens, cost
    execute_tool shell       one tool call: name, call id, failed or not
  step 2
    ...
```

Names and attributes follow OpenTelemetry's conventions for generative AI
(`gen_ai.request.model`, `gen_ai.usage.input_tokens`, `gen_ai.tool.name`),
which are still marked as in development. What has no convention yet starts
with `milyan.`. `milyan bench` writes the task and the run number on the
session's span (`milyan.bench.task`, `milyan.bench.run`). A session that did
not complete, a failed model call and a failed tool call are error spans.

Only timing and counts are exported. The task, the prompts, the model's
replies, tool inputs and tool outputs never leave the process this way.

Export never stops a run. If the backend is down or refuses, the spans are
dropped, one warning is printed, and the last line of the run says how many
went out and how many were lost.

## Run in Docker

With `driver: docker` every session gets its own container, started from
`image`, and removed when the session ends. The harness needs the `docker`
program and a running engine.

```yaml
sandbox:
  driver: docker
  image: python:3.12-slim   # needs sh, setsid, cat and grep; Debian, Ubuntu and Alpine images have them
  memoryMb: 2048            # optional cap per container
  cpus: 2                   # optional cap per container
```

What the container gets (a benchmark task that brings its own image is
different: nothing is mounted, and the container keeps the image's working
directory, user and default capabilities, with at most 4096 processes):

- The session's directory, mounted at `/workspace`. No other part of the
  host, and none of the harness's environment variables.
- The network the policy's `egress.allowHosts` gives it: none for `[]`, any
  host for `["*"]`, and only the named hosts for a list (next section).
- The user running the harness, not root; no Linux capabilities; at most 512
  processes.

On a network that inspects TLS traffic and signs it again with its own
certificate authority, nothing in a container can fetch over HTTPS until the
container trusts that authority. Point `caCertFile` at its certificate in PEM
form; a relative path starts at the config file's directory:

```yaml
sandbox:
  driver: docker
  image: python:3.12-slim
  caCertFile: corporate-root.pem
```

The certificate is added to the image's own bundle, and `SSL_CERT_FILE`,
`CURL_CA_BUNDLE`, `REQUESTS_CA_BUNDLE`, `PIP_CERT`, `NODE_EXTRA_CA_CERTS` and
`GIT_SSL_CAINFO` are set to the bundle for every command.

A command past its time limit is ended inside the container, together with
everything it started. `milyan bench` records the CPU time and peak memory of
each container in `results.jsonl` (`sandboxCpuMs`, `sandboxPeakMemoryBytes`).

If the harness itself is killed, its containers stay. `milyan sweep` finds
and removes them; see "Clean up after a harness that died".

The tests that start real containers skip themselves when no engine answers.
Set `MILYAN_REQUIRE_DOCKER=1` to make a missing engine a failure, as CI does.

### The toolbox

Without more, every command and every file read or write of a session is a
`docker exec` of its own: a new process on the host and a round through the
Docker engine each time. With a toolbox, the harness copies one small
program into the container at the start, starts it once, and sends it the
session's work over that one connection.

```sh
scripts/build-toolbox.sh        # static Linux binaries for amd64 and arm64, in target/toolbox-dist
```

```yaml
sandbox:
  driver: docker
  image: python:3.12-slim
  toolboxDir: target/toolbox-dist   # relative to this config file
```

One call measured on an Apple Silicon laptop (Docker Engine 29, 50 calls of
each kind, `cargo run --release --example call_latency`):

| | `docker exec` | toolbox |
| --- | --- | --- |
| A command that does nothing | 25 ms | 0.5 ms |
| Read a small file | 25 ms | 0.5 ms |
| Write a small file | 26 ms | 0.5 ms |

A session spends most of its time waiting for the model, so this shortens a
session by a little: 25 ms for each tool call. What else changes:

- The image needs less. Without the toolbox it must have `sh`, `setsid` and
  `cat` for the harness's own work; with it, the harness needs `sh` only to
  install certificates (`caCertFile`). The `shell` tool still runs `sh` and
  `search` still runs `grep`.
- The toolbox is a static binary: it runs in any Linux image of its
  architecture, whatever C library the image has, or none.
- It runs as the container's user with the container's environment, like
  any command of the session. It has no access the session does not have.
- It idles at about 0.3 MB of memory. That, and what it holds while it
  passes a file or a command's output along, counts in the container's
  `sandboxPeakMemoryBytes`.
- One answer carries at most 1 MiB of a command's stdout and 1 MiB of its
  stderr; the rest is dropped and the text says so. A file above 4 MiB is
  moved with `docker exec` instead.
- If the toolbox dies in a session, the harness prints `[toolbox] stopped
  ...` once and the session goes on through `docker exec`. The command that
  was running when it died is reported as failed and is not run again.
- The harness and the toolbox must be built from one source tree. A start
  with another protocol version is refused.

### Traffic limited to named hosts

```yaml
# in the policy
egress:
  allowHosts: [pypi.org, "*.pythonhosted.org", github.com]
```

An entry is a host name. `*.` in front stands for every host under the name,
not the name itself. No scheme, port or path.

How it is enforced, per session:

1. The session's container is put on a Docker network of its own that has no
   route to the outside. From there it reaches no host, by name or by
   address, and no outside name resolves.
2. A proxy (Squid) starts in a second container, on that network and on
   Docker's ordinary one. It passes a request only when the host is listed,
   on ports 80 and 443 only.
3. The container's `HTTP_PROXY` and `HTTPS_PROXY` variables (both spellings)
   point at the proxy.

A program that ignores the proxy variables reaches nothing: the closed
network is the lock, the proxy is the one door. Both go away with the
session.

Hosts the session asked for and did not get are reported: `[egress] not
allowed by the policy: ...` at the end of `milyan run`, `deniedHosts` in a
benchmark's `results.jsonl`.

What to know:

- The proxy image is `ubuntu/squid:6.6-24.04_edge`; set
  `sandbox.egressProxyImage` in the config for another. The image needs `sh`
  and `squid`.
- The proxy checks the host name the client asks for and does not open TLS
  traffic. It cannot tell what is sent to an allowed host: a host that
  accepts uploads from anyone, or that fronts for other sites, is a way out.
  List as few hosts as the work needs.
- Only HTTP and HTTPS pass. Git over SSH, and anything else that is not on
  port 80 or 443, does not.
- The `local` driver does not limit traffic at all, whatever the policy
  says. The `kubernetes` driver uses the same proxy behind a NetworkPolicy;
  see "Run in Kubernetes".
- A benchmark task that needs the internet runs under a list too; its
  fetches to hosts not on the list fail.

## Run in Kubernetes

With `driver: kubernetes` every session gets its own pod. The harness needs
the `kubectl` program on its path and signs in the way you do: any cluster
and any sign-in plugin your kubeconfig names.

```yaml
sandbox:
  driver: kubernetes
  image: python:3.12-slim
  toolboxDir: ../target/toolbox-dist   # optional, see "The toolbox"
  kubernetes:
    context: my-cluster        # a kubeconfig context; never the current one by default
    namespace: agents-team-a   # must exist
    runtimeClass: gvisor       # optional
    nodeSelector:              # optional
      pool: agents
    imagePullSecrets: [registry-key]   # optional
    maxLifetimeMinutes: 360    # optional; 360 when not set
```

`context` has no default on purpose. The current context of a kubeconfig is
whatever cluster was used last, and a session must not start there by
accident.

`deploy/kubernetes/role.yaml` holds the rights the harness needs in the
namespace: pods, `pods/exec`, `pods/log` and network policies, and nothing
outside the namespace.

What a session's pod is:

- No token for the cluster's API, and no addresses of the cluster's services
  in its environment.
- In the ordinary layout: user 1000, not root; every Linux capability
  dropped; no privilege escalation; the runtime's default seccomp profile.
  This passes the "restricted" pod security profile, and the tests run in a
  namespace that enforces it.
- `/workspace` is an empty volume. Nothing of a node is mounted.
- `sandbox.memoryMb` and `sandbox.cpus` are the container's limits.
- The cluster ends the pod after `maxLifetimeMinutes`, also when the harness
  is gone.
- A benchmark task that brings its own image runs as that image's user and
  in its working directory, as in Docker. A namespace that enforces the
  restricted profile refuses such a pod when the image's user is root.

### The workspace is copied

A pod runs on another machine, so the session's directory cannot be mounted.
The harness copies it into the pod when the session starts and copies it
back when the session ends, as one tar stream each way.

- Until the session ends, the directory on your machine does not change.
- A file the session removed is removed on your machine only when the
  harness copied it in itself. A file you made in the directory while the
  session ran is never removed.
- What comes back was written by the model. Only files, directories and
  links are unpacked, never through a link that leads out of the directory
  and never to a path with `..` in it. What is left out is printed.
- When the copy back fails, the pod is left running and the error names it,
  so the work is not lost. The cluster ends it at the end of its lifetime.
- When the harness is killed, nothing is copied back. `milyan sweep --save`
  copies the work out of the pod it left behind.
- The whole directory crosses, `.git` and build output too. Measured on a
  laptop against a cluster on the same machine: a 3 MB repository adds under
  0.1 s each way; a 70 MB repository with 6,850 files adds about 1 s at the
  start and 4 s at the end.
- The image needs `tar`.

### The network is closed by a NetworkPolicy

- `allowHosts: []`: the pod takes no connection and opens none. It reaches
  no other pod, not the cluster's API and not the cluster's name service.
- A list of hosts: the pod reaches one address, its own proxy pod, on the
  proxy's port. The proxy is the same Squid as in Docker and decides by host
  name. The pod is given the proxy's address, not a name, so it needs no
  name service.
- `allowHosts: ["*"]`: no policy.

A cluster obeys a NetworkPolicy only when its network plugin does, and says
nothing when it does not. So the harness does not trust the policy: after
the pod starts it tries a connection from inside the pod to the cluster's
API and hands the pod to the session only once that connection is refused.
If it is still open after 30 s the session does not start, and the error
says the cluster does not enforce network policies.

The check is not a formality. On the test cluster (k3s) a new pod reached
the cluster's API for the first 0.3 to 0.5 s of its life, although its
policy was made before it. Nothing of the model runs in that time: the pod
only sleeps until the check passes.

The check needs `nc` or `bash` in the image. An image with neither is
refused when the network must be closed.

### Limits

- A pod has no limit on the number of processes of its own; Kubernetes sets
  that per node. Docker sandboxes have one.
- Starting a session takes about 3.5 s on the test cluster, against 0.2 s
  for Docker: the pod's start and the network check.
- Without a toolbox every command is a `kubectl exec`: about 95 ms on the
  test cluster, more on a cluster far away or with a sign-in plugin that
  runs each time. With a toolbox a command is under 1 ms, as in Docker. When
  the connection to the toolbox breaks, the session goes on through
  `kubectl exec` and says so once.
- Extra certificate authorities (`sandbox.caCertFile`) go into
  `/milyan/ca-bundle.crt` with the image's own, and the usual variables
  point at it. A program that reads only the system's own store does not see
  them unless the pod runs as root.
- Pods that a killed harness left behind stay until the end of their
  lifetime, or until `milyan sweep` removes them.
- Tests against a cluster run only when `MILYAN_KUBE_CONTEXT` names a
  context. CI runs them against a kind cluster.

## Run the harness from another program

A program that starts `milyan run` and shows its work somewhere else should
not take the lines on stderr apart: they are for people and may change.
Give it a file instead:

```bash
milyan run --config my-config.yaml --events events.jsonl "fix the failing test"
```

The file gets one JSON object per line, while the session runs. Every line
has `type`, `seq` (from 0, without gaps) and `ms` (since the start).

| `type` | Fields | When |
| --- | --- | --- |
| `started` | `schema`, `harness`, `model` | First line. `schema` is 1 |
| `message` | `text` | The model's text of one turn, in one line |
| `tool_started` | `id`, `name`, `input` | A tool call passed its checks |
| `tool_finished` | `id`, `name`, `is_error`, `content`, `truncated`, `bytes` | The call returned. `content` is cut at 64 KiB |
| `guardrail` | `check`, `verdict`, `reason` | A check did not allow something |
| `compacted` | `strategy`, `changed`, `tokens_before`, `tokens_after` | The history was shrunk |
| `subagent_started`, `subagent_finished` | `agent`, and `task` or `stop` | A subagent got a task, or ended |
| `done` | `completed`, `ended_by`, `stop`, `detail`, step, call and token counts, `cost_micro_usd`, `model_ms`, `tool_ms` | Last line: the session ran to an end |
| `failed` | `error` | Last line: the harness could not run it |
| `interrupted` | `signal` | Last line: a signal ended it |

- A file without one of the three last lines is of a harness that was
  killed.
- `cost_micro_usd` is `null` when the model has no price in the config. It
  is not zero.
- Every text goes through the redactor first, as everything the model
  reads does.
- stdout and stderr are the same with and without `--events`.
- `schema` goes up when a field changes its meaning or goes away, not when
  one is added. Ignore fields and types you do not know.

### Say who the agent is, and let it say how the task ended

A program that runs agents of its own has three more things to give. Each
is a file, so that a long text needs no quoting and is in no process list:

```bash
milyan run --config my-config.yaml --events events.jsonl \
  --task-file task.md --system-prompt-file agent.md --end-tools end-tools.json
```

- `--task-file`: the task, in place of the argument.
- `--system-prompt-file`: text that goes after the harness's own system
  prompt. Subagents get it too. It goes through the redactor first.
- `--end-tools`: tools by which the model itself says how the task ended.
  The program names them, so that they are the tools its agents are told
  about:

```json
[
  {"name": "complete_stage", "description": "The stage is complete.", "means": "completed"},
  {"name": "report_error", "description": "The stage cannot go on.", "means": "failed",
   "inputSchema": {"type": "object", "properties": {"reason": {"type": "string"}},
                   "required": ["reason"]}}
]
```

A call to an end tool ends the session: the model is not asked again. The
`done` line then has `ended_by` with `tool`, `means` and `input`, and
`completed` is what the tool means. Without a call `ended_by` is `null`.

- Exit code 4: the model called a tool that means `failed`. Exit code 0:
  it called one that means `completed`, or gave a last answer.
- The first call stands. A second in the same reply changes nothing.
- A call that lacks an argument the schema lists under `required`, or gives
  it empty, is refused and the session goes on. Nothing else of the schema
  is checked.
- Only the main agent sees the end tools.
- The policy's `tools.allow` must let the names through.

## Clean up after a harness that died

A harness removes its container or pod when a session ends. One that is
killed cannot. Two things deal with that.

**A harness that is asked to stop tidies up.** On Ctrl-C, or `kill` without
a number, `milyan run` stops the session, copies a pod's workspace back,
removes its sandbox and exits with code 130. A second Ctrl-C leaves at once
and leaves the sandbox behind.

**`milyan sweep` finds what is left.**

```bash
milyan sweep                              # Docker on this machine: list only
milyan sweep --config my-config.yaml      # and the namespace the config names
milyan sweep --config my-config.yaml --remove
```

```
KIND       NAME                     SESSION       AGE    MADE BY                      STATE
container  milyan-s-17987-1-36663   s-17987-1     2h10m  this machine, process 36663  orphan
container  milyan-s-17990-1-40112   s-17990-1     4m     this machine, process 40112  in use
pod        milyan-s-17988-1-36664   s-17988-1     2h09m  this machine, process 36664  orphan
pod        milyan-s-17001-3-912     s-17001-3     3d02h  ci-runner-7, process 912     unknown
```

Every container, network, pod and network policy carries labels that say
which process on which machine made it. The sweep sorts by them:

| State | Meaning | With `--remove` |
| --- | --- | --- |
| `in use` | Made on this machine by a process that still runs | Stays |
| `orphan` | Made on this machine by a process that is gone | Removed |
| `ended` | A container or pod that has stopped by itself | Removed |
| `unknown` | Made on another machine, or before the labels existed | Stays, unless `--older-than` |
| `old` | Unknown, and older than the age given with `--older-than` | Removed |

- Without `--remove` nothing is removed.
- `--older-than 6h` (also `90m`, `2d`) is for what another machine made:
  whether its harness still runs cannot be seen from here, so you name the
  age past which you are sure. It never applies to what this machine made.
- `--tenant <id>` looks only at what the sessions of one tenant made.
- An orphan pod can hold a session's work that is on no disk of yours: the
  workspace was copied in and never came back. The sweep does not remove
  such a pod unasked. `--save <dir>` copies the workspace to
  `<dir>/<pod name>` first, under the same rules as at the end of a session;
  `--discard` removes the pod without. A pod that stays keeps its network
  policy.
- The exit code is 1 when something that was to be removed stays.

Limits:

- A process number is given out again after its process ended. When the
  number of a dead harness now belongs to another process, its sandbox
  shows as `in use` and stays.
- Only `milyan run` tidies up on a signal. `milyan bench` does not; sweep
  after a benchmark that was interrupted.
- Nothing sweeps by itself. In a cluster, a pod also ends at the end of its
  lifetime (`maxLifetimeMinutes`), but stays listed until it is removed.
- Containers and pods made before this step have no record of who made
  them and show as `unknown`.

## Commands

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cargo run -p milyan -- --version
```

The toolchain version is pinned in `rust-toolchain.toml`. CI runs the format,
lint and test commands on every push (`.github/workflows/ci.yml`).

## Build steps

1. Workspace scaffold: four crates, lints, one error type, `milyan --version`. (done)
2. Engine types and the eight traits, signatures only. (done)
3. Stubs for providers, tools, MCP modes, A2A, sandbox, secrets. (done)
4. Guardrail pipeline, every check as a stub, policy files, config loading. (done)
5. Telemetry, context, bench and code index stubs; toolbox protocol messages; CI. (done)

After the boilerplate:

6. Walking skeleton: OpenAI-dialect provider, local sandbox, built-in tools, session loop, `milyan run`. (done)
7. Claude Messages dialect. (done)
8. Measurable runs: stop reasons, prices and prompt caching, retries, `milyan bench`. (done)
9. Docker sandbox: one container per session, CPU time and peak memory per run. (done)
10. Terminal-Bench 2 adapter: one image per task, the task's own tests as the score, a time limit per session. (done)
11. OpenTelemetry export: one trace per session over OTLP/HTTP. (done)
12. Rate limiter: calls in flight, requests per minute and tokens per minute, per endpoint. (done)
13. Egress limited to named hosts: a closed network and a filtering proxy per Docker session. (done)
14. Toolbox inside the container: commands and files over one connection instead of one `docker exec` each. (done)
15. Deterministic guardrails: allowed tools, budget (tokens, money, time), approval on the terminal, loop detection. (done)
16. MCP: client over stdio and HTTP; regular, deferred and FlowCortex modes. (done)
17. MCP code mode: scripts whose tool calls are checked one by one. Circuit breaker and idempotency checks. (done)
18. Context manager: token estimate, clearing of old tool results, summaries. (done)
19. Subagents: a tool that gives a task to another agent, nested and in parallel within the policy's limits. (done)
20. Code mode scripts run in a child process with an empty environment. (done)
21. A git worktree for each subagent that runs beside others. (done)
22. A2A client: tasks for outside agents. (done)
23. Code index: `code_definition`, `code_references` and `code_outline` tools over tree-sitter. (done)
24. Secret redactor: credentials are removed from tool results and the task before the model sees them. (done)
25. Model-based checks: a judge model finds injected instructions in tool results and reviews the final answer for unsupported claims and for work off the task. (done)
26. Kubernetes sandbox: one pod per session, the workspace copied in and back, the network closed by a NetworkPolicy that is checked from inside the pod. (done)
27. Sweep: `milyan run` removes its sandbox when it is asked to stop, and `milyan sweep` finds and removes what a killed harness left in Docker and Kubernetes. (done)
28. Event stream: `milyan run --events <file>` writes what a session does as JSON lines, for a program that runs the harness; and a release job builds static Linux binaries for arm64 and amd64. (done)
29. A program gives the agent: `--task-file`, `--system-prompt-file` and `--end-tools`, so that a platform says who the agent is and the agent says how the task ended. (done)
30. Fixes from a code review: usage of failed runs, end tools, commands still running at scoring, budget for replies and the judge, refused answers; the session split into parts. (done)
31. Benchmark page from raw results: `run.json` and `scripts/bench_page.py`. (done)
