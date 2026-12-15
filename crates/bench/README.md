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
cargo test -p levitas-bench                   # smoke-check every script
```

Suite layout:

- `frontend_*`: lexer (runtime/tool/trivia), parser, static analysis, and
  bytecode compilation over generated small/medium/large sources.
- `core_*`: direct `levitas-core` value clone/equality/repr, operator,
  comparison, indexing/slicing, linear-map lookup/insert, number formatting,
  JSON, and direct builtin/method dispatch costs.
- `lang_*`: end-to-end Levitas scripts covering literals, arithmetic,
  bitwise, comparisons, logic, variables/scoping, control flow, calls,
  closures, lists, maps, strings, bytes, records, enums, pattern matching,
  exceptions, builtins, `std.math`, `std.json`, `std.cell`, modules, and
  host interop. Each script loops internally so parsing/compilation and
  interpreter setup stay small relative to the measured op. Script bodies live
  in `fixtures/scripts/<group>/<name>.lv` and are embedded with `include_str!`
  by the case list in `src/cases/`; module cases use the fixture project under
  `fixtures/project/`. The smoke tests fail if a fixture is unreferenced or a
  case is missing its fixture.
- `startup`: interpreter construction, bundled-module descriptor creation,
  and empty-source run paths.
- `allocations`: counting-allocator report over direct core operations and
  all language scripts (allocations, bytes, reallocations, deallocations per
  iteration), written to `target/criterion/allocations.md` and
  `allocations.json` (or `$CRITERION_HOME`).

Criterion is configured with a short warm-up/measurement window for the large
suite; override it on the command line (for example `--warm-up-time 3
--measurement-time 10 --sample-size 50`) when tracking a specific
optimization.

The GitHub Actions workflow `.github/workflows/bench.yml` runs on pull requests
comparing the PR's target base ref (input) against the PR's own head ref
(candidate). It can also be run manually with explicit `input_ref` and
`output_ref` values. Results are written as a delta comparison to the job
summary (including deterministic allocation count deltas) and uploaded as an
artifact.
