# Node capability audit

**Scope.** Engine baseline `2b27aac`, followed by the changes verified on this branch.
Of the 13 named node types, 11 use built-in executors, `workflow` uses a registered handler
and `execute` is reserved. Additional names require registration.

## Which component owns each decision?

| Developer intent | Owner | Boundary |
| --- | --- | --- |
| Call tools during a chat | `generate` | Model chooses calls during generation. Skills and MCP discovery supply tools. |
| Run a planned dependency graph | `supervisor` | One planning call. The scheduler controls order, retries and exit routing. |
| Run the same operation over an array | `iterator` | Item, index and shared data are explicit. No planner needed. |
| Reuse a named workflow | `workflow` | Preloaded child with isolated state. Different from a tool subgraph. |
| Work with external data | `data_connector` or `mcp` | The connector dispatches a driver operation. MCP calls a remote tool. |
| Pause for human input | `checkpoint` | The main executor owns suspension and resume. A subgraph cannot suspend its parent. |

## Verified changes after the baseline

- [Supervisor behavior](FLOW_SPEC.md#supervisor--plan-once-and-run-tool-subgraphs) is covered by
  [offline scheduler tests](../src/nodes/supervisor/scheduling_tests.rs). They use a scripted model and real YAML.
  They check plan rejection before dispatch, multiple prerequisites, blocked descendants, bounded parallelism,
  stable action IDs, retries, final-batch limits, timeout, partial tool traces and exclusive exit paths.
- [Node boundary tests](../tests/node_boundaries.rs) cover iterator → transform → response ordering and failures,
  parent/child isolation and mapping, inline versus file skills, and the reserved executor's error.
- Reproduce with `cargo test --offline --lib --test execution_safety --test node_boundaries --test workflow_eval`.
  Cached dependencies and loopback access for the workflow evaluation fixture are required. No live model key is needed.
- Remaining constraints include the shared subgraph runner, child checkpoint propagation, live connector behavior
  and editor round trips. The Supervisor changes do not introduce an additional planning or summarization call.

## Baseline evidence

Paths below are relative to `src/nodes/` unless otherwise specified. Line numbers and
coverage gaps in this inventory refer to `2b27aac`, before the changes above.

## Inputs, outputs and state

### `start`
- Exposes all workflow inputs when `output` is empty. An explicit mapping selects state paths and gives missing paths a null value.
- Local tests in `start.rs:48,69` cover both modes. Add a partial mapping with a missing path and an unrelated input to check that the latter stays private.

### `response`
- Maps state paths to response fields. Missing paths become null and an empty mapping produces an empty object.
- `response.rs:51` tests mapping. `tests/execution_safety.rs:352` checks preservation across a pause.
  `tests/workflow_eval.rs:86` distinguishes missing keys from null. Add a case with two reachable responses.

### `checkpoint`
- Maps fields like `response`. The main executor pauses and returns resumable state. Running the node executor alone only maps fields.
- `tests/execution_safety.rs:183–352` covers legacy snapshots, sibling completion, multiple pauses, new input and avoiding repeated side effects.
  A checkpoint inside a child workflow still needs an explicit resume contract.

### `transform`
- Runs inline Rhai `script` before considering a named `file` in the transform registry. Variables are available by name and via `_vars`.
  A map becomes output fields. Other values appear under `result`.
- `transform.rs:252–547` has 15 local tests covering scripts, helpers, bindings and errors. Check the same failing script on a main graph and a tool branch.

## Models and iteration

### `generate`
- Uses provider, model, variables and an optional template. Can combine subgraph tools, skills and discovered MCP tools.
  Returns text in `output` or named schema fields. Missing fields receive typed defaults. Invalid JSON also preserves raw text in `output` (`generate.rs:742–790`).
- `generate.rs:1101,1111` tests rendering and schema examples. `tests/workflow_eval.rs:55` exercises a local HTTP model fixture.
  `tests/integration_tests.rs:29–122` uses Qwen. Assert exactly which branch ran and simulate conflicting tool names and malformed model replies locally.

### `supervisor`
- Uses `user_input`, a provider, model, planner template and named subgraph tools. Plans once, then runs actions with dependencies and retries.
  Returns `task_result`, `exit_reason`, `_usage` and individual `action_*` fields.
- Ready actions run serially even with `parallel`. Failed actions count as completed dependencies. A deadlock forces a pending action (`supervisor.rs:302,564,588,648`).
- `supervisor.rs:756–781` tests parser helpers. `tests/integration_tests.rs:209` uses Qwen and checks basic completion.
  Use a fixed plan to verify concurrency, failed dependencies, retry counts and cycle handling.

### `iterator`
- Runs a named subgraph for each array item with optional index and shared variables. Null and empty input yield zero results.
  Returns ordered `results`, counts, optional indexed `errors` and `_usage`. Defaults to serial execution, at most 1,000 items and concurrency 5 when parallel.
- Serial `fail_fast` stops at the first error. Parallel execution waits for all futures before checking failures (`iterator.rs:57–101,215–237,288–333`).
  No direct test found. Cover wrong input types, limits, ordering, concurrency and side effects under both failure policies.

## External data and tool discovery

### `data_connector`
- Accepts `data_source_id` and `operation`, or legacy `source` and `connection`. Dispatches to REST, GraphQL, S3/MinIO, PostgreSQL,
  Qdrant, Redis, MySQL/MariaDB or MongoDB. Outputs vary by driver. REST returns `status`, `data` and `headers`. GraphQL may include `errors`.
- `data_connector.rs:577` tests template substitution. `connectors/redis.rs:812–1031` has 17 local helper tests.
  Test both configuration forms against the same fixture and verify how driver errors reach downstream nodes.

### `mcp`
- Invokes a named `tool` on a configured `server` using variables as arguments. Returns `result`, object fields and timing.
  Initialization can fail the node. A call failure can instead yield `_error: true`, `_error_message` and a null result (`mcp.rs:374–424`).
- `mcp.rs:433–451` tests client setup, auth and IDs. `examples/test_mcp.rs:24` uses a public server.
  Add local protocol fixtures for transport errors, JSON-RPC errors and tool replies carrying `isError`.

### `mcp_tools`
- Lists one page from a configured server and exposes `tools`, `server` and `_tool_count` for `generate` (`mcp.rs:178,304`).
- Shares the client tests above. `examples/test_mcp.rs:102–142` uses a public server and a DeepSeek key.
  Test pagination, empty discovery and collisions with subgraph and skill tools at `generate.rs:557`.

### `skill_set`
- Resolves named skills from inline content first, then `content_file`. Stores full content in `skills` plus `_skill_count`.
  `generate` can load a skill or a declared reference on demand (`skill_set.rs:40–88`, `generate.rs:67,510`).
- `examples/test_skill_set.rs:25,129` needs DeepSeek. Add local cases for duplicate names, missing files, undeclared references and initial prompt contents.

## Composition and extensions

### `workflow`
- Registered by the builder (`src/engine/builder.rs:367`). Maps variables into an isolated, preloaded child workflow.
  Each `output` key names a parent field and its value selects a child response field. Missing child fields are omitted.
- Returns `_status`, `_timing_ms`, optional string `_error` and, with `capture_child_state`, `_child_executions`. Child checkpoint state is omitted (`workflow_node.rs:65–136`).
- `src/engine/builder.rs:706` tests directory loading. `examples/ut_advanced.rs:115,166` uses Qwen. Add local child success, failure, pause and missing-reference cases.

### `execute`
- Recognized by the node factory but always returns an unimplemented error (`mod.rs:414,440`). No output contract or direct regression test found.
  Verify the IDE and CLI flag it before execution.

### Custom node types
- The main executor resolves registered names to handlers that read configuration and state and return a field map (`src/engine/executor.rs:1438`).
  Unregistered names fail. `search` has no dedicated executor (`mod.rs:410–416`).
- Local probes in `tests/execution_safety.rs:31,82,111` cover cancellation and retry deadlines. Add a registered handler inside a tool subgraph.

## Cross-node acceptance checks

`generate.rs:148`, `supervisor.rs:707` and `iterator.rs:278` share `subgraph_runner.rs:59–168`.
It checks bindings or upstream output availability, skips main-graph condition and error routing, and calls the factory directly.
This bypasses registered handlers, including `workflow`. Stalled graphs log a warning and can return partial output.

1. Run the same branch and error fixtures in the main graph, an iterator and both model tool paths with scripted model replies.
   Compare executed node IDs, error routes, output fields and side-effect counts. Require explicit errors for unsupported nesting.
2. Run a named child and a registered probe in each context. Verify input isolation, renamed outputs and a defined outcome for child pauses.
3. Export YAML from the IDE, load it through the SDK and CLI, then reopen and export it again. Compare parsed bindings, edge conditions,
   tool references and child mappings, then replay fixed inputs and compare results. Include null, missing and invalid values.

## YAML and the developer IDE

The engine accepts versions `0.1` and `1.0`. Validation checks main-graph structure, node IDs,
edge references and required generate provider/model fields. It does not establish that every nested
reference or runtime capability is available. The planner's prerequisite array is a JSON response
extension. It requires no new workflow YAML version.

Static review of the RicePrompt editor at `65558a4`, in `src/lib/workflow-yaml.ts`, identifies
three cases to include in the first round-trip suite. These observations are from source inspection.

| Case | What can change | Assertion after import, edit and export |
| --- | --- | --- |
| Supervisor configuration, lines 1237–1278 and 2143–2214 | Input bindings, timeout, result size, concurrency and failure threshold can be omitted. | Preserve `variables.user_input`, `timeout`, `max_result_length`, `max_concurrency` and `fail_on_tool_count`, including explicit zeros. |
| Tool ownership, lines 483–493 and 1804–1841 | An iterator-only subgraph can disappear when only Supervisor toolboxes are collected. | Every referenced subgraph survives even if it has no Supervisor owner. |
| Branch expressions, lines 1760–1765 and 2714–2783 | Unknown predicates can become `exists`. Mixed boolean operators lose grouping. | Replay `contains`, `not_contains`, `matches` and a mixed expression, comparing branch IDs as well as outputs. |

For the IDE, use the same workflow as the input for CLI edits, canvas rendering, execution and Inspect.
Preserve unsupported expressions and fields verbatim or report a diagnostic before saving.
Compare parsed values and execution traces, including exactly which tools ran. Textual YAML equality alone
cannot establish runtime support.
