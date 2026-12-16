# levitas-bench

Internal criterion-driven microbenchmark suite for the Levitas language
runtime. It complements the cross-language `lang-bench` harness with
fine-grained measurements of front-end, core value/operator, bytecode VM, and
standard-library behavior so performance work can target specific hot paths.

```
cargo bench -p levitas-bench                  # full suite
cargo bench -p levitas-bench -- lang_lists    # filter by group/name
cargo bench -p levitas-bench -- --list        # list all benchmarks
cargo bench -p levitas-bench -- --test        # quick correctness pass
```

Suite layout:

- `frontend_*`: lexer (runtime/tool/trivia), parser, static analysis, and
  bytecode compilation over generated small/medium/large sources, including
  async functions, async arrows, and top-level `await`.
- `core_*`: direct `levitas-core` value clone/equality/repr, operator,
  comparison, indexing/slicing, linear-map lookup/insert, transfer snapshot
  build/materialize, number formatting, JSON, and direct builtin/method
  dispatch costs.
- `lang_*`: end-to-end Levitas scripts covering literals, arithmetic,
  bitwise, comparisons, logic, variables/scoping, control flow, calls,
  closures, lists, maps, strings, bytes, records, enums, pattern matching,
  exceptions, builtins, `std.math`, `std.json`, `std.cell`, `std.task`
  and async/await, `std.channel`, `std.isolate`, `std.time`, `std.fs`,
  modules, and host interop. Each script loops internally so
  parsing/compilation and interpreter setup stay small relative to the
  measured op. Script bodies live in `fixtures/scripts/<group>/<name>.lv` and
  are embedded with `include_str!` by the case list in `src/cases/`; module
  and isolate module-transfer cases use the fixture project under
  `fixtures/project/`, and filesystem cases read fixtures under `fixtures/fs/`.
- `startup`: interpreter construction, bundled-module descriptor creation,
  and empty-source run paths.
- `allocations`: counting-allocator report over direct core operations and
  deterministic language scripts (allocations, bytes, reallocations,
  deallocations per iteration), written to `target/criterion/allocations.md`
  and `allocations.json` (or `$CRITERION_HOME`). The same global allocator
  tracks live bytes, adding two per-region columns: `peak_bytes` (high-water
  mark of live bytes above the measurement baseline) and `retained_bytes`
  (net live-byte change across the measured region — nonzero signals
  state/leak retained past the measured work). Async/channel suspension
  scripts whose exact allocation counts vary with cycle-collector traversal
  order are timing-only in `language` and excluded here.
- `steps`: deterministic VM work counters over the `lang_*` script cases
  (`cargo bench -p levitas-bench --bench steps --features vm-counters`).
  Counts logical instructions executed, VM/method calls, awaits, and a full
  per-opcode histogram; scripts are run twice in fresh interpreters and any
  case whose counts differ is skipped. Written to
  `target/criterion/steps.md` and `steps.json` (or `$CRITERION_HOME`). The
  `vm-counters` feature is off by default so timing benchmarks never include
  the per-instruction instrumentation.

Criterion is configured with a short warm-up/measurement window for the large
suite; override it on the command line (for example `--warm-up-time 3
--measurement-time 10 --sample-size 50`) when tracking a specific
optimization.

The GitHub Actions workflow `.github/workflows/bench.yml` is run manually via
`workflow_dispatch` and is not triggered automatically on pull requests. It
can run the full suite or a selected section (`all`, `frontend`, `core`,
`lang`, `startup`, `allocations`, or `steps`), and can either compare an explicit
`input_ref` against `output_ref` or benchmark a single ref (`output_ref`,
defaulting to the current ref). Results are written to the job summary and
uploaded as an artifact: a delta comparison in compare mode, or a single-ref
timing and allocation report in single mode.
