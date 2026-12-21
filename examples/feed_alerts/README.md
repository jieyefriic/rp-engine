# From a JSON Feed export to rule-based alerts

Run `cargo run --example feed_alerts` for the bundled engineering feed, or
`cargo run --example feed_alerts -- feed.json` for an existing UTF-8 export.
The runner reads a local file and prints a JSON report; it does not fetch URLs,
load credentials, call models or send notifications.

## The two stages

`json_feed` binds `variables.text` and emits `items`. It accepts the JSON Feed
version strings for 1 and 1.1 and projects each item into id, optional url,
title (empty when omitted), text and zero-based source_index. Text uses
content_text, falling back to summary only when content_text is absent/null.
Nonempty text is required. HTML-only entries fail; HTML is not converted.
Other JSON Feed fields are ignored. This is a text projection, not a complete
JSON Feed conformance validator. Feed order is preserved.

`feed_alerts` binds `variables.items` and takes `operation.rules`. Each rule
requires an id and nonempty any list; exclude defaults to empty. Terms are
case-insensitive literal substrings of title or full text, never regular
expressions. Any exclusion overrides all positives for that rule. Matches do
not cross the title/text boundary. Unicode lowercase is used, not linguistic
stemming, accent normalization or full Unicode case folding.

The report contains item_count, matched_items, unmatched_items, alert_count,
rule_counts and alerts. An item can match multiple rules. Alerts preserve
item order then rule order, with item_id, source_index, original URL, title,
a 240-character prefix excerpt, and evidence identifying each matching term
and whether it occurs in title and/or full text. A hit may occur beyond the
excerpt; evidence does not imply the excerpt contains the hit.

## Example and limits

The sample yields 3 items, 1 matched item, 2 alerts (security + releases).
The sponsored security entry is excluded. Edit workflow.yaml to change rules.

Limits: 2 MiB raw feed and normalized text; 2000 items; unique nonblank IDs
<=512 UTF-8 bytes; 1..32 unique nonblank rule IDs <=128 bytes; <=16 combined
positive/exclusion terms per rule, each nonblank and <=128 bytes. Missing URLs
are allowed; supplied URLs must be absolute HTTP(S), without embedded credentials.
Normalized inputs are revalidated, including unique source indexes.

Malformed input fails the whole node rather than silently dropping entries.
Results contain source data. This is a stateless report: no persistent seen-ID
store, cross-run deduplication, delivery, scheduling or relevance ranking.
Run `cargo test --test feed_alerts` for the offline workflow contract tests.
