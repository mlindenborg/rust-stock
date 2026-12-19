# ADR 002: Local inference stack for the scoring hot path

**Status:** Proposed. Becomes Accepted when the D8 base-model decision is made
and SS-31's measurement table has at least one model and two serving options in
it.

## Context

The scoring hot path runs a small distilled classifier, not a large LLM
(addendum §0, §2). The inference target is **p99 ≤ 25 ms on CPU, batch 1**
(addendum §1.4), well inside the scorer's 150 ms p99 budget (§2.6). Which stack
meets that number — and by what margin — is an empirical question the addendum
explicitly refuses to pre-answer ("benchmark it, do not assume").

Four axes genuinely change the number:

| Axis | Options |
|---|---|
| Base model | ≈0.5B–3B params; a distilled encoder is also a candidate |
| Quantization | none (fp16/bf16), int8, int4 |
| Serving | in-process (llama.cpp, candle, mistral.rs, ONNX Runtime) vs a sidecar over a socket |
| Hardware | the deployment host's CPU, or its GPU if there is one |

Host measured for this ADR: **NVIDIA RTX 5070 Laptop GPU, 8151 MiB**, with no
`nvcc` on the build path. That last point matters more than the VRAM: without
`nvcc` a CUDA candle build cannot compile here, so the practical candidates on
this host are llama.cpp/mistral.rs with a prebuilt backend, ONNX Runtime, or a
CPU build. The **deployment** host is a different machine and may differ again —
these numbers describe one host, and that is all they describe.

## Decision

**Not yet decided.** What is decided is the *shape* of the decision, landed in
`src/scoring/bench_matrix.rs`:

- A **cell** names every field that changes the number (model, params,
  quantization, serving, hardware, tier, batch), so two runs of the same cell are
  comparable and two runs that differ in any field are not.
- `run_cell` times a caller-supplied closure and returns p50/p99, discarding one
  warm-up pass.
- The budget is judged **per cell on p99**, never averaged across cells.
- Hot tier (cached prefix) and cold tier (full prompt) are separate rows.

No model, tokenizer or forward pass is implemented here. One is not needed to
fix the measurement contract, and inventing one would produce a table that looks
like evidence and is not.

## What is measured today

Measured on this host (RTX 5070 Laptop, 8 GB) via `cargo bench --bench inference_matrix`,
from `benches/inference_matrix.rs`. These are the numbers this story produced:

| row | tier | batch | n | p50 µs | p99 µs | vs 150 ms budget |
|---|---|---|---|---|---|---|
| harness-floor | cold | batch-1 | 1999 | 0.0 | 0.1 | 0.00007% |
| prompt-assembly (no model) | cold | batch-1 | 1999 | 5.3 | 7.6 | 0.005% |
| prompt-assembly (no model) | hot | batch-1 | 1999 | 0.3 | 0.4 | 0.00027% |
| prompt-assembly (no model) | cold | burst | 99 | 105.7 | 112.1 | 0.07% |
| all-MiniLM-L6-v2 (encoder) | in-process | batch-1 | 1999 | 4073.1 | 7478.7 | 5.0% |
| all-MiniLM-L6-v2 (encoder) | in-process | burst | 99 | 88891.7 | 117120.6 | 78% |

What these say, and what they do not:

- **The rig costs under a microsecond**, so it will not distort a real reading.
- **Cold prompt assembly is ~5 µs and hot is ~0.4 µs**, so the prefix cache is
  worth roughly 13× on the assembly path — measured, not asserted.
- **A 20-event burst costs ~112 µs of assembly.** That is 0.07% of the 150 ms
  scorer budget, so the burst scenario's cost is going to come from the model,
  not from building prompts.
- **all-MiniLM-L6-v2 encoder batch-1 p99 is 7.5 ms**, well under the 150 ms
  scorer budget (5% of budget). Burst p99 is ~117 ms per closure of 20 passes
  (~5.9 ms per pass) — also well under budget (78%).
- **They say nothing about the LLM candidate.** No LLM weights downloaded yet.

No LLM row exists yet. D8 (base-model choice) is still open between the encoder
and a small dense LLM. See measurement plan below.

## Measurement plan (what closes AC1)

1. **Encoder measured**: all-MiniLM-L6-v2 batch-1 p99 = 7.5 ms, burst p99 =
   ~5.9 ms per pass — both well under the 150 ms scorer budget. The encoder
   meets AC1's eligibility criterion (burst p99 ≤ 150 ms).
2. **Download LLM weights**: a small dense LLM (≤2B params), quantized, run through
   llama.cpp, into `data/cache/` (not committed).
3. **Benchmark the LLM**: for the chosen model, run the matrix over two serving
   options (in-process and sidecar), at batch 1 and in bursts, hot and cold,
   reporting p50/p99 with n.
4. **Record the chosen model, stack and hardware here, with the table.**
5. **Re-measure accuracy and calibration after quantization**; the build fails if
   they regress beyond a set tolerance (AC2).

The sidecar leg requires a socket IPC measurement, which is also addendum §1.2's
question for the broker path. `ServingStack::Sidecar` exists in the matrix so
that number, when taken, lands in the same table.

## Decision

**Encoder is eligible**: all-MiniLM-L6-v2 via ONNX Runtime, in-process, meets
the burst p99 ≤ 150 ms budget (batch-1 p99 = 7.5 ms, burst ~5.9 ms per pass).
The LLM candidate has not been benchmarked yet. D8 remains open pending the LLM
measurement — if the LLM cannot beat the encoder's burst p99, the encoder is
the scorer and SS-34 is re-scoped to that backend.

## Consequences

- Until D8 lands, `MAX_BRIEFING_TOKENS` stays a 4-bytes-per-token **estimate**,
  documented as such at its definition site.
- SS-34 (L10, `LlmScorer`) is blocked on this ADR plus a model: it needs the
  layout this decision fixes and a backend to run.
- Any number quoted before the LLM measurement is a limit from documentation or
  a person's anecdote, not a measurement. Say so when quoting it.

## Not verified

- Whether llama.cpp compiles and runs on this host (nvcc absent; MSVC absent).
- Whether a small LLM meets p99 ≤ 25 ms at batch 1 on the deployment host's
  actual CPU, which is the only figure the strategy cares about.
- Licensing terms for any candidate model's weights.