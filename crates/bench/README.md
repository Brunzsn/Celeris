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
  `std.env`, `std.process`, modules, and host interop. Each script loops
  internally so parsing/compilation and interpreter setup stay small relative to the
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

## Persistent/chunked container evaluation (#104)

Decision: keep the `Rc<Vec<...>>` list/map representation. Per the issue's
acceptance criteria ("If rejected, document rationale and close with #96
capacity fix accepted as the pragmatic limit"), the #96 spare-capacity COW
clone is the accepted limit for these shapes; no persistent/chunked
representation is adopted, and no code behavior changes. Tracker #82 is
updated from the closing PR.

Measured with the release `allocations` harness (counting allocator,
per script run) on dev `4b2186e` (post-#96), with the pre-#96 report at
`a86532f` from #104. Peak/retained are the harness region values (three
interpreters co-resident), comparable like-for-like with `a86532f`:

| shape | allocations | bytes | reallocs | peak live | retained | at `a86532f` bytes/reallocs | logical copy floor |
| --- | ---: | ---: | ---: | ---: | ---: | --- | ---: |
| `lang_cell/container_state` | 2,212 | 13,564,252 | 8 | 83,481 | 27,084 | 24,189,415 / 1,009 | 502,500 elems × 24 B = 12,060,000 |
| `lang_maps/cow_set` | 1,154 | 2,347,083 | 12 | 33,373 | 20,988 | 3,112,615 / 512 | 500 × 64 pairs × 48 B = 1,536,000 |
| `lang_lists/cow_append` | 1,143 | 1,192,139 | 5 | 28,120 | 20,163 | 1,577,818 / 505 | 500 × 64 × 24 B = 768,000 |
| `lang_records/write_shared_cow` | 3,176 | 120,584 | 5 | 28,065 | 21,168 | 118,376 / — | 1,000 × 2 fields × 24 B = 48,000 |
| `lang_records/nested_write` | 10,221 | 66,343 | 5 | 31,341 | 24,429 | 72,264 / — | record path-copy, O(fields) |

#96 is verified landed: COW-clone reallocations are gone (residual
single-digit reallocs are interpreter machinery; the counting test in
`crates/stdlib/tests/cow_capacity_allocations.rs` asserts 0 reallocs and
2 allocations per cell-loop iteration). What remains is the inherent
full-container copy: `container_state`'s 12.06 MB logical floor is 89% of
the measured bytes (the rest is bounded spare capacity, at most 64 slots
per clone, plus Rc boxes); `cow_set`/`cow_append` floors are 64–65%
(the rest is the same bounded spare). Records are unaffected by any
list/map redesign.

Chunked projection (arithmetic, not a measured prototype; flat chunks of
32 behind an `Rc`, so `size_of::<Value>()` stays 24): `container_state`
element copies would fall 502,500 → ~15,400 last-chunk copies
(32.6×) plus 16,190 pointer copies (129,520 B), roughly 0.95 MB
allocated vs 13.56 MB measured. At the benchmarks' sizes the map/list
gains are only ~3× (`cow_set` ~1,552 B/iteration vs
(64+32)×48 B buffer + box; ~29× only at 1,024 entries),
and chunked-by-entry leaves map lookup an O(M) scan.

Why rejected despite the projection:

- Common-case tax (SPEC §13.1 cold start / lowest peak memory,
  §13.3 "cheap values"): every `Value::list(Vec)` producer (range,
  slice, concat, repeat, keys/values/items, JSON parse, transfer
  materialize) would chunk (extra pointer-vector and per-chunk
  allocations, plus copying out of the caller's Vec) or be rewritten
  chunk-direct; appends to a unique chunk still reallocate/re-copy the
  last chunk (≤31 elements) where a unique `Vec` push is amortized
  O(1) with zero allocations (counting-test verified). Small lists go
  from 2 allocations to ≥3. The contrived shared-mutation shapes are
  not the large-suite realistic workloads (SPEC §13.2/§13.5).
- Ripple: production-path files contain 60 `Value::List(` and 38
  `Value::Map(` occurrences (plus 19 in test files), 56
  `list_items(`/`map_pairs(` uses returning contiguous slices, and 33
  `make_list_mut`/`make_map_mut` uses returning `&mut Vec` (stdlib
  pop/insert/remove/extend, `descend_mut`/`set_final`, VM sort's
  `(**items).clone()` + `Rc::new(sorted)`, `map_insert(&mut Vec)`).
  None of the `&Vec`/`&mut Vec` surface survives chunking unchanged;
  the public host API `as_list_slice`/`as_map_slice` cannot return a
  contiguous slice of a chunked container without materializing a copy.
  Sort/slice/concat/repeat would materialize and re-chunk (extra O(n)
  copy + allocations) on every call.
- Transfer/collector/eq/hash/repr/JSON are all feasible over ordered
  chunk iteration (snapshot format `TransferNode::List(Vec<NodeId>)`
  unchanged; dedup by outer `Rc` pointer; collector edges walk chunks),
  but every consumer above must be audited and rewritten; map
  equality/hash duplicate-key logic indexes pairs positionally. An RRB
  trie adds tree + mutable-builder machinery for no asymptotic gain over
  flat chunks at n ≈ 1,000 (both path-copy ~32 nodes/pointers).

Revisit if profiling of realistic workloads shows shared-container
mutation dominating, if shared mutation of ≥10³-element containers
becomes common, or if the host contiguous-slice API can change. Until
then the representation stays a single spare-capacity COW `Vec` per
container (SPEC §4.3, §13.3).
