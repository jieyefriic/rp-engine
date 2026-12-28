# Resumable batch runs and human review

Run a fixed set of JSONL inputs through one prepared workflow. Each record gets
an independent graph, durable progress, and its own checkpoint queue. A paused
or failed record leaves the other slots available. The runner works with existing
YAML and uses the main graph's `checkpoint` semantics.

## Try the offline quiz

With the Rust dependencies cached, run from the repository root.

```sh
cargo run --offline --example batch_review
```

The [example](../examples/batch_review/main.rs) reads [three submissions](../examples/batch_review/submissions.jsonl)
and a [grading workflow](../examples/batch_review/grade.yaml). It creates a private
temporary journal and simulates a teacher's decision. No credentials are needed.

1. `grade` checks three choices against A, C, B. It awards one point per exact
   match. Any choice outside A through D goes to `teacher` with its one-based
   question number, submitted value and expected answer. A missing answer array
   or an array of the wrong length fails that record.
2. With admission limited to two records, `paper-17` finishes with 3 points.
   `paper-18` earns one point and pauses on `C?` for question 2. `paper-19` waits.
3. A fresh engine reopens the journal. The simulated teacher awards one point
   for the ambiguous mark. `finalize` checks that the extra credit is an integer
   from zero through the number of uncertain answers. The final scores in input
   order are 3, 2 and 2. A third pass starts zero records.

This rubric handles a fixed quiz with normalized choices. It has no OCR,
fuzzy answer matching or external gradebook writes.

## Run the same workflow across processes

Use a toolchain with standard library file locking (tested on Rust 1.92). Keep the journal path
and both input files stable across invocations. The first command below returns
exit code 1 because one submission needs review and another is pending.

```sh
cargo build --offline --bin rp-batch
work=$(mktemp -d)
flow=examples/batch_review/grade.yaml
papers=examples/batch_review/submissions.jsonl
target/debug/rp-batch "$flow" "$papers" "$work/progress.jsonl" --limit 2 --jobs 2
```

Inspect `rows[1].review.request`. Copy the ticket from `rows[1].review.ticket`
into a decision file after reviewing that submission. In this example the
reviewer accepts the uncertain answer.

```sh
printf '%s\n' '{"id":"paper-18","ticket":"REPLACE_WITH_TICKET","review":{"additional_points":1}}' > "$work/reviews.jsonl"
target/debug/rp-batch "$flow" "$papers" "$work/progress.jsonl" --decisions "$work/reviews.jsonl"
target/debug/rp-batch "$flow" "$papers" "$work/progress.jsonl" --limit 0
```

`rp-batch` writes a JSON report to stdout. Keep workflow scripts quiet to avoid
mixing their printed output with that report. Exit 0 means all rows completed,
1 means work remains, and 2 means the command, input, journal or storage failed.
Reopen the journal after a storage error to see which outcomes persisted.

## Inputs, scheduling and recovery

- Each nonblank UTF-8 JSONL line is a workflow input object. A unique, nonblank
  string `id` is required. The whole object reaches `start`. `reviews` is reserved.
  The runner checks record shape, IDs and decisions before dispatch. Workflow
  input validation happens separately for each record.
- `--jobs N` controls concurrent records, default 1. A workflow can use its own
  parallel nodes inside each slot. `--limit N` admits at most N never-started
  records in input order. Use `--limit 0` alone to inspect progress. Submitted
  reviews and explicitly selected retries do not consume this allowance.
- A decision line has exactly `id`, `ticket` and an object `review`. It fills
  `input.reviews.<checkpoint_id>`. With ordinary start passthrough, bind
  `start.reviews.teacher`. Use simple checkpoint IDs that work in state paths.
  A workflow validates the content of each review. The host authenticates and
  authorizes reviewers. Tickets correlate responses with a particular pause.
- Submit one decision per record per pass. A second pause gets a fresh ticket.
  The engine acknowledges parallel checkpoints in node-ID order. Decisions
  for different checkpoint IDs coexist. A later visit to the same checkpoint
  replaces that checkpoint's prior answer. Omit already acknowledged decisions
  on the next run. Unknown, stale, duplicate or ineligible tickets block the
  invocation before any record runs.
- `rows` follows the current input order. Each row includes `id`, `status`,
  cumulative `attempts` (including continuations), and `ran` for this pass.
  `counts` totals each status plus the records executed this pass. `ran` overlaps
  the status counts. Only completed rows expose final `output`. Failure categories
  omit raw script and provider errors.

| Status | Behavior when reopening the same journal |
| --- | --- |
| `pending` | Start subject to `--limit`. |
| `completed` | Return saved output and skip execution. |
| `paused` | Wait for a decision matching the current ticket and ID. |
| `failed` | Inspect `failure`. `--retry-failed` selects failed attempts, including timeouts and partial runs. |
| `interrupted` | A durable start has no durable outcome. Reconcile any external effects before using `--retry-interrupted`. |

A retry starts the record from the beginning unless it was continuing a review.
In that case the previous checkpoint and ticket remain available. Submit a
decision again with the corresponding retry flag. A new answer can correct an
invalid review. Retries may repeat operations since the last saved checkpoint.
Use idempotency keys derived from the record ID and operation for external writes.

## Rust API and storage boundaries

`Engine::run_batch(&workflow, records_jsonl, decisions_jsonl, journal_path, options)`
uses `batch::BatchOptions` and returns a `batch::BatchReport`. Pass an empty
string for no decisions. The same engine registrations serve every record.
`Engine::resume_prepared` also accepts `ResumeParams` and merged input directly.
Callers using that lower-level API must match the snapshot to the workflow.

The journal is private, trusted, append-only JSONL. A single process holds an
exclusive file lock. Each start and outcome is flushed and synced separately.
An incomplete trailing event is ignored and removed on the next append.
An invalid header or corrupt complete event stops recovery. Use a local filesystem
with reliable file locking. Keep backups and never edit, rotate or truncate a
live journal. A new path creates a new batch.

The header binds the serialized prepared workflow and sorted input records with
SHA-256. Reordering rows is supported. Changed records, additional IDs, changed
YAML configuration or changed expanded credentials can require a fresh journal.
External files, plugin implementations, model behavior and host registrations
are outside that comparison. Keep them stable. The digests detect mismatched
inputs and provide no authentication of journal contents.

Checkpoint entries include the saved input, node outputs and execution history.
The journal can retain sensitive material after review. Protect both reports and
journals and expire them according to your retention policy. New journals use
mode 0600 on Unix. The runner reads the full dataset and retains current outputs
and pending checkpoints in memory. Startup replays the journal. Use separate
batches for large datasets. Avoid shared mutable resources such as a common
memory writeback file when enabling concurrent records.
