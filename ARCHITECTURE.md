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
              │  tool mode:    lex_with_trivia()/parse_tool()
              │                (comments + whitespace)    │
              └───────┬──────────────┬─────────────┬─────┘
                      │ AST/literals │ tool AST +  │ tool AST
                      ▼              │ trivia      ▼
        ┌───────────────────────┐      │  ┌───────────────────────────┐
        │ celeris-core          │      │  │ celeris-fmt               │
        │ values · COW · host   │      │  │ syntax-only layout pass   │
        │ ops · runtime errors  │      │  │ (parse_tool validation;   │
        └───────────┬───────────┘      │  │  no resolver/evaluation)  │
                    │ runtime values     │  └───────────────────────────┘
                    │                    ▼
                    │        ┌───────────────────────────┐
                    │        │ celeris-analysis          │
                    │        │ bindings: function-wide   │
                    │        │ locals / pattern bindings │
                    │        │ analyze() facts +         │
                    │        │ definite undefined refs   │
                    │        └──────┬──────────────┬─────┘
                    │               │ facts        │ facts
                    ▼               ▼              ▼
        ┌───────────────────────┐  ┌───────────────────────────┐
        │ celeris-executor      │  │ celeris-lint              │
        │ tree-walker interpreter│ │ parse_tool + analysis facts│
        │ shared binding collect.│ │ span-based diagnostics     │
        │ future VM uses analysis│ │ (rule catalogue incremental│
        └───────────────────────┘  └──────────────┬────────────┘
                                                  ▼
        ┌──────────────────────────────────────────────────────────┐
        │ celeris-diagnostics                                      │
        │ Span · SourceMap · Severity · Diagnostic{code,span,...}  │
        └──────────────────────────────────────────────────────────┘
```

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
  types (function values store parameter/body ASTs) and re-exports `Number`
  for compatibility.
- `celeris-analysis` owns shared semantic facts and binding collection
  (`collect_function_locals`, `collect_block_bindings`, `analyze`). The
  executor uses its binding collection for frame slots; lint uses its analysis
  facts. Future VM slot/capture analysis and lint semantic rules extend this
  crate rather than re-walking the AST in each consumer.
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
- AST node spans and the full slot/capture/def-use model in
  `celeris-analysis`;
- the lint rule registry, configuration, suppression directives, and fixes
  (the `Diagnostic` label/fix fields are reserved for them).
