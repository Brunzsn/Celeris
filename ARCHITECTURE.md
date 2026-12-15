# Celeris Architecture

This document records the implementation architecture behind the language
specification (`SPEC.md`). The spec defines behavior and compatibility
contracts; this document defines crate boundaries and data flow so runtime and
tooling share one front end without adding startup cost to scripts.

## Layers

```
                               source text (.cel)
                                      │
                                      ▼
              ┌──────────────────────────────────────────┐
              │ celeris-syntax                           │
              │  lexer: Token { kind, Span } + trivia    │
              │  parser: AST, ParseError { Span }        │
              │  number: shared numeric literal model    │
              │  runtime mode: lex() -> tokens -> AST    │
              │  tool mode:  lex_with_trivia()/parse_tool│
              │               (comments + whitespace)    │
              └───────┬────────────────┬─────────────┬───┘
                      │ AST/literals   │ tool AST +  │ tool AST
                      ▼                │ trivia     ▼
        ┌───────────────────────┐      │  ┌───────────────────────────┐
        │ celeris-core          │      │  │ celeris-fmt               │
        │ values · COW · host   │      │  │ syntax-only layout pass   │
        │ ops · runtime errors  │      │  │ (parse_tool validation;   │
        └───────────┬───────────┘      │  │  no resolver/evaluation)  │
                    │ runtime values   │  └───────────────────────────┘
                    │                  ▼
                    │        ┌───────────────────────────┐
                    │        │ celeris-analysis          │
                    │        │ bindings: function-wide   │
                    │        │ locals / pattern bindings │
                    │        │ analyze() facts +         │
                    │        │ definite undefined refs   │
                    │        └──────┬──────────────┬─────┘
                    │               │ facts        │ facts
                    ▼               ▼              ▼
        ┌────────────────────────────────┐  ┌────────────────────────────┐
        │ celeris-executor               │  │ celeris-lint               │
        │  bytecode VM (default)         │  │ parse_tool + analysis facts│
        │   resolver · compiler · protos │  │ span-based diagnostics     │
        │   register frames · exceptions │  └────────────────────────────┘
        │  tree-walker (differential     │
        │   oracle, selectable engine)   │
        │  shared modules/host/collector │
        └───────────────┬────────────────┘
                        │ host contract
                        ▼
        ┌──────────────────────────────────────────────────────────┐
        │ celeris-stdlib                                           │
        │ builtins · list/map/string/bytes methods · std modules   │
        └──────────────────────────────────────────────────────────┘
```

## Bytecode VM pipeline

1. **Scope/capture analysis** (`executor/src/interpreter/vm/compiler.rs`)
   builds function-wide local slots, free-variable capture sources (local or
   parent capture), and module-global slot references. Captures are snapshotted
   at closure creation as `Rc<[Option<Value>]>`; `None` is the uninitialized
   marker. Compiled closures are `Value::VmFunction` and retain no AST.
2. **Compiler** emits fixed-width 32-bit words with an 8-bit opcode, compact
   8-bit register/constant fields and a `WIDE` escape prefix for larger
   indices. Each proto carries constants, names, parameter metadata, compressed
   and direct instruction-to-line maps, exception handlers, and side tables
   for calls, methods, places, patterns, constructs, slices, formatting,
   loops, and finally dispatch.
3. **VM runtime** (`executor/src/interpreter/vm/runtime.rs`) uses reusable
   heap frames with a register array (locals + stack-disciplined temporaries),
   a safe dispatch loop, an exception table over instruction ranges, and
   finally completion records in frame-side try state. Calls between VM
   functions run on the frame stack; native/host callbacks may re-enter the VM
   synchronously. Statement boundaries clear dead temporaries and run the
   same lazy Cell-rooted cycle-collector check as the tree-walker.
4. **Shared runtime services** in `interpreter.rs` (module loading,
   imports/exports, host callbacks, native modules, Cell cycle collection,
   embedding entry points) are used by both engines. Module globals live in
   module-owned slots distinct from local slots; imports are separate
   read-only bindings. The tree-walker remains selectable through
   `Engine::TreeWalker` for differential testing.

## Dependency rules

- `celeris-diagnostics` has no dependencies; everything tool-facing uses its
  byte `Span` and `SourceMap` line/column mapping.
- `celeris-syntax` depends only on `celeris-diagnostics`. It is the single
  lexer/parser/number-literal authority. Runtime consumers call `lex` /
  `parse` / `parse_source` and pay no trivia-retention cost; tools call
  `parse_tool` / `lex_with_trivia` to get the same tokens plus comments and
  whitespace with spans.
- `celeris-core` owns runtime values, copy-on-write behavior, operators,
  errors, and the host/native-module contract. It consumes syntax AST/literal
  types (tree-walker function values store ASTs; VM closures store proto ids
  and compact capture snapshots) and re-exports `Number` for compatibility.
- `celeris-analysis` owns shared semantic facts and binding collection
  (`collect_function_locals`, `collect_block_bindings`, `analyze`). The
  executor's VM compiler and the tree-walker use its binding collection; lint
  uses its analysis facts.
- `celeris-fmt` depends on syntax + diagnostics only and must not depend on
  analysis, lint, or executor.
- `celeris-lint` depends on syntax + analysis + diagnostics (+ stdlib for
  builtin names). It uses tool-mode parsing so comment/trivia data is available
  for future directives, and builds diagnostics against source spans.
- `celeris-executor`, `celeris-repl`, `celeris-test`, and the public
  `celeris` embedding crate use syntax directly; tooling crates are only
  invoked by the CLI subcommands.

## Current boundaries and next steps

The crate boundaries and core data types above are in place. Deliberately left
for incremental feature work inside these boundaries:

- lossless CST/Doc-IR formatter over the existing trivia/token spans;
- parser error recovery and multiple syntax diagnostics;
- AST node spans and the full slot/capture/def-use model shared in
  `celeris-analysis` (the VM currently performs its own slot/capture graph
  in the executor compiler);
- the lint rule registry, configuration, suppression directives, and fixes
  (the `Diagnostic` label/fix fields are reserved for them).
