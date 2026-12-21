# From a project manifest to a critical-path report

Run `cargo run --example project_plan` for the bundled launch project, or
`cargo run --example project_plan -- path/to/project.json` for your own file.
The executable only reads the input and prints JSON. It loads no credentials and
does not call a model, contact a service or execute the listed tasks.

1. `project_manifest` reads `variables.text`: a JSON object with `tasks`.
   Each task has a unique nonblank string `id`, an unsigned integer `duration`
   and optional `depends_on` (IDs). It emits `manifest`. Missing references,
   self-links and duplicate dependencies are errors. Unknown fields are rejected.
2. `critical_path` reads `variables.manifest` from that parser or another node.
   It validates again and rejects dependency cycles. It emits `report` with:
   `duration`, `tasks` (earliest/latest start/finish, slack and critical),
   `critical_edges` and a deterministic `topological_order`.
   A zero-slack task is critical. All zero-slack, time-tight dependency edges
   are returned, so multiple equally long paths are not arbitrarily discarded.
   Isolated critical tasks appear in the task list, even with no critical edges.

The sample's minimum dependency-only duration is **12 units**. The critical
chain is brief → design → build → review → launch; copy has **4 units of slack**.
Durations use a single caller-defined unit; all offsets start at zero. Zero
duration is allowed for milestones. Disconnected components share the same
project completion horizon. Task rows and edges sort by IDs; topological ties
also sort by ID, regardless of input row order.

This is critical-path analysis under unlimited parallel resources, NOT staffing
or calendar scheduling. It assumes finish-to-start dependencies without lags.
It does not model weekends, resource contention, release dates or uncertainty.
With constrained resources, reported duration is only a dependency lower bound.
It does not enumerate every possible critical path (which can be exponential).

Limits: 1..1000 tasks, <=10000 dependencies, IDs <=128 UTF-8 bytes, durations
0..1000000000. The text parser and CLI cap input at 2 MiB. These bounds keep integer
path sums below overflow and the algorithm bounded. Direct normalized manifests
are subject to the same graph limits. Invalid input fails the entire node.

`cargo test --test project_plan` exercises the actual YAML workflow, the sample
file, tied critical paths, zero-duration milestones, disconnected components,
deterministic ordering and invalid/oversized manifests.
