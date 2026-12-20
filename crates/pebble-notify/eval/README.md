# Smart notification evaluation

Synthetic, hand-labelled sets for the parts of #107 that decide when Pebble
interrupts you. No real mail is used.

| File | Label |
|---|---|
| `notify_cases.json` | the tier a careful person wants in **Smart** mode: `interrupt`, `digest` or `silent` |
| `deadline_cases.json` | the local due time, or `null` |
| `awaiting_cases.json` | whether a nudge is welcome |

`cargo run -p pebble-notify-eval -- --help` lists the options. Without a
model the tool prints `report-rules.md`, which `cargo test` checks.

The `report-deepseek-*.md` files are recorded model runs. A run of the same
model with thinking left on was not kept: it matched the 87% accuracy of
`report-deepseek-v4.1-flash.md`, but its median latency was 12.8 s
(3.5 s with thinking off) and 6 of 9 batches missed the app's 8 s limit, so
only 73% held as shipped. That is why the app turns thinking off for triage
and the briefing summary.
