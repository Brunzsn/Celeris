# Levitas Language Specification

Version: **0.1.0** (`lv 0.1.0`)

Status: **Living specification.** This document is the design source of truth
for Levitas and is kept ahead of the reference implementation: design decisions
are recorded here first, then implemented accordingly. The 0.1.0 interpreter in
`crates/executor/` implements the language semantics of §§2–11 with the
register-based bytecode VM as its default engine; §14.4 tracks implementation
status and the remaining standard-library and tooling gaps.

Levitas is a general-purpose, dynamically typed scripting language implemented
in Rust. It is designed to be **welcoming to people coming from high-level
languages** while staying **fast to start, small in memory, memory-safe, and
predictable at runtime**. Because the interpreter is written in Rust, its
standard library and third-party native modules can be backed by Rust code.

### How to read this document

The specification is organized by topic. Every section from §2 through §13 is
**normative design** for Levitas, whether or not the 0.1.0 interpreter already
implements it; there is no separate "core" versus "future" part. Current
implementation status is tracked separately in §14.4.

| Part | Sections | Meaning |
|---|---|---|
| I — Orientation | §1 | Identity, goals, stable principles, and the newcomer's guide to deliberate differences. |
| II — Language | §§2–11 | Lexical structure, grammar, values and types, operators, statements and evaluation, methods, builtins, modules, standard library/native modules, and errors/diagnostics. |
| III — Runtime and tooling | §§12–13 | CLI, REPL, linter, test runner, formatter; performance, footprint, and the bytecode VM. |
| IV — Status and policy | §§14–15 | Core commitments, under-consideration candidates, non-goals, 0.1.0 implementation status, and compatibility policy. |

Terms used throughout:

- **Specified / normative** — part of the Levitas design in this document,
  regardless of whether 0.1.0 implements it yet.
- **Implementation status** — what the 0.1.0 reference interpreter actually
  implements and where it lags the specification; tracked in §14.4.
- **Under consideration** — a candidate feature with no commitment (§14.2).
- **Non-goal** — deliberately rejected for the core language (§14.3).
- **Reference detail** — an implementation behavior recorded for completeness;
  not a compatibility guarantee (for example, exact diagnostic wording).

This specification is kept **ahead of the implementation**: design decisions are
recorded here first and the interpreter follows. Where this document and the
0.1.0 interpreter disagree, the specification is authoritative and the
interpreter is to be updated (§14.4).

---

## 1. Identity, Goals, and Scope

### 1.1 What Levitas is

Levitas is a scripting language in the Python/Lua family, built for automation,
glue code, data wrangling, teaching, and embedding in Rust applications. It
combines:

- **A readable, low-ceremony surface.** `for ... in`, `if`/`else`,
  `function`, brace-delimited blocks, indexing, slicing, Python-style bounds,
  and word-form boolean operators (`and`, `or`, `not`).
- **Value semantics by default.** Every value is immutable from the outside.
  Assignment, parameter passing, returns, and closure capture copy a shared
  handle; mutation path-copies before writing, so aliases never observe each
  other's mutations. Explicit shared mutable state is opt-in through
  `std.cell` boxes and native host handles (§10.4, §10.5).
- **A lean, predictable runtime.** Deterministic reference counting without a
  general tracing garbage collector, deterministic errors, and no hidden
  global service required to run a script.
- **Concurrency without a global lock.** Parallel work runs in isolates with
  private heaps and no GIL; cooperative async tasks provide structured
  concurrency within an isolate. Explicit shared state stays opt-in (§6.7,
  §10.7).
- **Memory-safe and leak-free without a general GC.** The interpreter and
  native modules are written in Rust, so memory safety is enforced by
  ownership and the type system rather than by a tracing collector. Levitas
  values are reference-counted handles whose graph is acyclic except for
  cycles that pass through shared handles (`cell`, `task`, or `channel`);
  those cycles are reclaimed by the scoped shared-handle collector and the
  thread-safe channel-graph collector with zero overhead for scripts that
  never create one (§10.5, §10.7). Leaks and
  dangling references are defects, not accepted costs of convenience.
- **A fast, small footprint.** Levitas targets the fastest cold start and the
  lowest peak memory among mainstream dynamic scripting languages (§13).
- **Rust-backed reach.** The standard library and native modules are written in
  Rust and exposed through a uniform host interface (§10).
- **One toolchain.** The `lv` binary includes the runner, REPL,
  linter, test runner, and formatter (§12).

Levitas 0.1.0 keeps a small core, not the finished identity. The language
includes modules, recoverable error handling, records/enums/pattern matching,
bytes, explicit shared state, host/native modules, and the bytecode VM, while
the standard library and tooling continue to grow under the properties in §1.3.

### 1.2 Design goals

1. **Approachable.** Syntax and defaults should feel natural to people coming
   from Python, JavaScript, Ruby, or Lua. Deliberate differences are few,
   motivated, and documented (§1.4). Diagnostics should teach rather than
   scold.
2. **Robust.** Real programs need modules, a standard library, recoverable
   errors, static tooling (`lint`, `test`, `fmt`), and clear failure
   modes. Convenience must never come from silent coercion or surprising
   aliasing.
3. **Memory-safe and leak-free without a general GC.** Memory safety is
   upheld by Rust ownership and validated at native boundaries; unreachable
   memory is reclaimed deterministically by reference counting. Cycles are
   possible only through shared handles (`cell`, `task`, or `channel`) and
   are reclaimed by the scoped shared-handle collector plus the thread-safe
   channel-graph collector for cross-isolate channels; scripts that never
   create such handles pay zero GC cost. Long-running scripts and embedders
   must not leak runtime-managed memory or released host resources.
4. **Fast to start, small in memory.** Cold start and peak memory are
   first-class product features, not incidental outcomes. They are measured
   and regression-gated (§13).
5. **Fast enough for real work.** The design in §§2–11 is the semantic
   reference; the register-based bytecode VM is its execution engine, without
   sacrificing cold start, memory, safety, or semantics (§13.4).
6. **Rust-backed ecosystem.** Scripts get native functionality through
   standard, embedder-registered, and dynamically loaded native modules, with
   opaque host values when a resource is not a plain Levitas value (§10).
7. **All-in-one toolchain.** Checking, linting, testing, and formatting ship in
   the `lv` binary itself (§12).
8. **Concurrent and predictable.** Isolates execute Levitas code in parallel
   with private heaps and no GIL, while cooperative async tasks multiplex
   within an isolate. Concurrency has explicit semantics: lazy async calls,
   structured task ownership and nested task scopes, deterministic
   single-isolate scheduling, persistent cooperative cancellation with
   explicit shielding for cleanup, and explicit value transfer across isolate
   boundaries (§6.7, §10.7).

### 1.3 Stable principles (what evolution must preserve)

- **Copy-on-write value semantics by default.** Aliases never observe each
  other's mutations of Levitas containers. `std.cell` handles and native host
  values are the explicit, documented exceptions because they represent shared
  mutable boxes or external resources (§10.4, §10.5).
- **Explicit shared state only.** Ordinary bindings, captures, and imports are
  value snapshots or read-only views; shared mutation requires a `cell` or a
  host value. Across isolates, ordinary values are copied and `cell` values
  become independent copies; channels and explicitly shared host values are
  the only concurrent handles. There is no global interpreter lock and no
  shared-heap threading of ordinary values (§6.7, §10.7).
- **Nominal data types and runtime pattern matching.** Data modelling uses
  COW `record` product types and closed `enum` sum types with named fields,
  qualified variants, and identity-by-declaration typing; `match` is a
  runtime-checked expression with top-to-bottom arms, guards, bindings, and a
  catchable no-match error, while static exhaustiveness checking is advisory
  only (§4.10, §4.11, §6.6).
- **Memory safety without a general tracing GC.** Safe Rust is the default in
  the interpreter and standard library; `unsafe` code, if any, is isolated at
  audited boundaries. Scripts cannot cause use-after-free, double-free,
  dangling references, or out-of-bounds memory access, and native boundaries
  validate opaque handles before use.
- **No general garbage collector; zero GC cost without shared handles.**
  Without shared handles, normal copy-on-write lists, maps, records, enums,
  bytes, strings, errors, and by-value closures form a strict DAG and are
  freed deterministically by reference counting. Every possible cycle must
  pass through at least one shared handle (`cell`, `task`, or `channel`), so
  a scoped collector traces only cycles rooted at those shared handles
  (including any records, enums, containers, closures, or queued values
  reachable from them), and a thread-safe channel-graph collector reclaims
  cycles that span isolate boundaries through shared channels (§10.7).
  Normal values carry zero GC header bytes, and scripts that never create a
  cell, task, or channel pay zero collector cost.
- **Leak-freedom is part of correctness.** The scoped shared-handle collector
  reclaims unreachable cell/task-rooted and isolate-local channel-rooted
  cycles, and the channel-graph collector reclaims cross-isolate
  channel-rooted cycles; cycles through host callbacks or embedder
  registrations are prevented by ownership rules
  (§10.4). Structured task scopes and bounded channels ensure tasks and
  queued values cannot outlive their owners or grow without bound (§6.7,
  §10.7). Memory growth in long-running workloads is treated as a bug and
  gated by tests.
- **Lexical scoping and static-friendly bindings.** Locals are determined per
  function, closures capture by value, and captured or imported bindings are
  read-only; caller frames are never visible.
- **Explicit semantics.** No implicit numeric/string coercion, no silent
  truthiness for `0`, `""`, `[]`, or `{}` (only `false` and `none` are falsy),
  and errors are reported rather than ignored.
- **Explicit text/binary separation.** `string` is an immutable sequence of
  Unicode scalar values; `bytes` is a COW buffer of octets with integer byte
  values 0–255. Conversions between them are explicit UTF-8 operations
  (`bytes(s)`, `b.decode()`), never implicit, and byte values are range-checked
  rather than silently truncated (§4.12).
- **Explicit formatting.** Formatted strings are opt-in `f"..."` / `f'...'`
  literals with `{expr}` Display interpolation and `{{`/`}}` literal braces;
  ordinary strings never interpolate, and there are no format specifications
  or printf verbs (§2.6).
- **No mandatory build step.** Scripts run directly from source and the runner
  is a single self-contained binary.
- **Didactic diagnostics.** Error messages explain the problem and, where
  useful, the fix.
- **Specification fidelity.** The bytecode VM must produce the observable
  semantics defined in §§2–11, including diagnostics, copy-on-write behavior,
  and memory guarantees (§13.4).

### 1.4 Coming from Python, JavaScript, Ruby, or Lua

These are the deliberate differences a high-level-language user is most likely
to meet first. Each is a consequence of the principles above, not an accident:

- **Truthiness is narrow.** Only `false` and `none` are falsy; `0`, `""`, `[]`,
  and `{}` are all truthy.
- **`and` / `or` return booleans, not operands.** They short-circuit, but
  `a or b` cannot be used as a default-value operator (`none or 0` is `true`).
- **Assignment in a function is function-wide local.** Any bare or compound
  assignment to a name anywhere in a function makes that name local for the
  whole function (Python-like). Reading it before assignment is an error, and
  it never mutates an enclosing function's variable. Mutating a module global
  container in place (`g.append(1)`) is allowed when `g` is not local.
  Captured bindings, imported bindings, and module namespaces are read-only
  (§6.4, §9.3).
- **Closures capture by value at definition time.** Later reassignments in the
  defining scope are not visible to the closure. Shared mutable state between
  closures is explicit through `std.cell`: `from std.cell import cell`,
  `c = cell(0)`, `c.get()`, `c.set(v)` (§10.5).
- **There is no block scope.** `if`, `while`, `for`, and `match` bodies/arms
  share the enclosing function frame; a loop variable or pattern binding
  remains bound after the construct.
- **Newlines terminate statements.** A newline ends a statement after a
  complete expression unless inside `()`, `[]`, or an expression `{}`, or
  the line ends with a continuation token (operator, comma, `=`, `=>`, etc.).
  Leading `.name` continues a fluent chain across lines, and `elif` / `else`
  may start a new line after `}`. A `(` or `[` on a new line does not continue
  the previous expression: `a` then `(b)` is two statements (§3.1).
- **Formatted strings are explicit.** Only `f"..."` / `f'...'` interpolate
  expressions, written `{expr}`; plain strings are never reinterpreted, so
  braces in JSON or pattern text stay literal. Use `{{` and `}}` for literal
  braces in a formatted string. Interpolated values use Display formatting
  (`print` rules) — no format specifications, conversion flags, or printf
  verbs (§2.6).
- **One `number` type, with exact integers inside it.** `type(1) == "number"`
  and `1 == 1.0`; integers are exact 64-bit values and floats are IEEE-754
  doubles (Lua-style). `/` always produces a float; integer overflow is an
  error; negative integer exponents produce floats; integral floats print
  without `.0` (`4 / 2` prints `2`). See §4.1, §4.4, §5.2.
- **Functions have defaults and keyword arguments, but no variadics.**
  Parameters with default values must follow required parameters; defaults are
  evaluated at call time, left to right, only for omitted arguments, and may
  use earlier parameters. Callers may pass keyword arguments (`f(timeout=30)`)
  after positional arguments, matched by parameter name and allowed in any
  order; built-in functions, built-in methods, host-value methods, and native
  functions are positional-only. There is no `*args` / `**kwargs` or
  keyword-only parameter syntax yet (§6.3).
- **Failures are catchable.** `try { ... } catch e { ... } finally { ... }`
  and `throw` handle runtime errors as `error` values with `.message` and
  `.kind`; parse/load errors and `exit()` are not catchable (§3.2, §6.2).
- **Methods must be called directly.** `x.method()` works; extracting
  `f = x.method` is an error. Read-only methods evaluate their receiver by
  value, so they work on captured or imported values. Mutating methods of
  copy-on-write containers (lists, maps, bytes) need a mutable place;
  mutating `cell` and host-value methods act through their shared handle and
  also work on captured/imported bindings and temporaries (§7.1, §10.3,
  §10.5).
- **Map dot-calls are method calls, not key lookups.** Maps remain pure
  dictionaries: `handler.run(5)` on a map with key `"run"` fails with
  `map has no method 'run'`; use `handler["run"](5)`. Keys named like map
  methods (for example `"get"`) call the built-in method, and parentheses do
  not bypass this. Records (§4.10) are the named, fixed-field data
  abstraction: `p.x` reads a declared field and unknown fields are errors;
  maps stay pure dictionaries.
- **Enums are nominal, closed, and matched at runtime.** `enum Shape {
  Circle { radius }, Empty }` declares a sum type with named payload fields;
  variants are always qualified (`Shape.Circle { radius: 2 }`), construction
  requires every field, and there are no positional payloads or methods. A
  `match` tests arms top to bottom with literal, binding, wildcard (`_`), and
  nested variant patterns plus optional guards. Because values are dynamically
  typed, matching is a runtime check: an unmatched value raises a catchable
  error instead of silently falling through (unlike Python), and a
  non-exhaustive match is only a `lv lint` warning when the possible
  variants are statically known. A block arm body evaluates to `none`; use a
  single-expression arm to produce a value (§4.11, §6.6).
- **Bytes are not strings.** `bytes` (`b"..."`) is a COW sequence of octets
  that is mutable through places, distinct from the immutable Unicode
  `string`. `b[i]` is an integer 0–255 and iteration yields integers;
  `b"a" != "a"`. Text conversion is explicit UTF-8 (`bytes(s)`, `b.decode()`),
  encoding errors are raised, and `print(b"hi")` shows the repr `b"hi"`, never
  raw bytes. Byte values are range-checked and never silently truncated
  (§4.12).
- **Iterators are stepped explicitly, and done is not `none`.** An iterator
  host value advances with `it.next()`, which returns a 2-element list:
  `[true, value]` while producing elements and `[false, none]` once exhausted.
  Because `none` is an ordinary element, check the flag (`[ok, v] = it.next()`),
  never the value. `for x in it { ... }` consumes iterator host values lazily,
  one element per iteration, while lists, maps, strings, and bytes still
  iterate a snapshot. Host failures raise catchable errors rather than
  reporting done.
  There is no `yield` generator syntax yet; if added it implements the same
  protocol (§10.3).
- **Comparisons do not chain.** `1 < 2 < 3`, `a == b == c`, `a < b == c`, and
  `x in ys in zs` are syntax errors; use parentheses (§3.3).
- **Async is explicit and lazy; parallel is isolates.** Calling an
  `async function` returns an unstarted task; nothing runs until it is
  `await`ed or started with `std.task.spawn`, and every task is owned by the
  task that started it. Cancellation is cooperative and persistent; use
  `std.task.shield` for async cleanup that must not be interrupted. There is
  no GIL: `std.isolate.spawn` runs work in a separate isolate with its own
  heap, and values cross isolate boundaries by copy (or explicit shared
  handles), never by shared memory (§6.7, §10.7).
- **NaN cannot be a map key.** A map key that is or contains NaN raises
  `cannot use NaN as a map key` (§4.8).
- **Containers compare structurally; functions compare by identity.** Maps
  iterate in insertion order but compare equal without regard to order.
  Records and enum values compare structurally but only within the same
  declaration (§4.10, §4.11). Cells, host values, and record/enum type values
  compare by identity.

### 1.5 Specification and implementation status

This document specifies the full Levitas design; the 0.1.0 reference
implementation implements the language semantics of §§2–11, including the
concurrency runtime (async/await, tasks, channels, isolates, and async host
operations; §§6.7, 10.7), and includes the register-based bytecode VM (§13.4)
as its execution engine. Some standard-library modules and full tooling
(§§10.5, 12) remain gaps listed in §14.4; the linter,
test runner, and formatter exist as initial `lint`, `test`, and `fmt`
subcommands with a small rule/format subset. Where this specification and the
current interpreter disagree, the specification is authoritative and the
interpreter is to be updated.

---

## 2. Lexical Structure

### 2.1 Source text

A program is a sequence of Unicode characters (a UTF-8 file or REPL input).
Line numbers start at 1; column numbers start at 1 and count Unicode scalar
values (`char`s). Errors report `line:col`.

### 2.2 Whitespace and comments

- Any Unicode whitespace (`char::is_whitespace`) is skipped between tokens.
- **Line comment:** `//` through the end of the line (newline not consumed).
- **Block comment:** `/* ... */`. Block comments **nest**: each `/*` increments
  depth and each `*/` decrements it. An unterminated block comment is a lex
  error at the opening `/*` position, flagged as end-of-input (`is_eof`).

### 2.3 Keywords

These identifiers are reserved and are always keywords:

```
import    from    as      function  async   await   if      else
while     for     in      return    break   continue true    false
none      and     or      not       record  try     catch   finally
throw     enum    match   elif
```

Everything else matching the identifier rule is a variable/name.

### 2.4 Identifiers

```
ident := ( ASCII_ALPHA | '_' ) ( ASCII_ALPHANUM | '_' )*
```

Only ASCII letters, ASCII digits, and `_` are permitted. Non-ASCII characters
cannot appear in identifiers (they produce `unexpected character '…'`).

### 2.5 Number literals

Number literals are decimal with no sign (sign is a unary operator).
Levitas has one `number` type with exact 64-bit integer and IEEE-754 double
representations (§4.1, §4.4, §5.2):

- **Integer literals** have digits `0-9` only (no decimal point, no exponent)
  and are parsed as exact `i64` values. An integer literal outside the signed
  64-bit range is a lex error: `integer literal out of range` (write a float
  literal with `.0` or an exponent, or use `float()`, for larger values).
- **Float literals** have a fractional part or exponent and are parsed as
  `f64`:
  - optional fractional part `.` **only when followed by a digit**. `1.`
    lexes as integer `1` followed by `.` (Dot).
  - a leading-dot literal is accepted when `.` is followed by a digit: `.5`
    is float `0.5`.
  - optional exponent `e`/`E` with optional `+`/`-`, consumed **only when
    at least one digit follows**. Thus `1e` lexes as number `1` then identifier
    `e`; `1e+3` is float `1000`; `1e-2` is float `0.01`; `1.0` is float.
- Float text is parsed with Rust `str::parse::<f64>()`; an unlikely parse
  failure falls back to `0.0`. There is no literal syntax for `inf` or `nan`
  (they can still arise via arithmetic or conversion builtins).
- No underscores or hex/binary/octal literals are supported (under
  consideration, §14.2).

### 2.6 String and bytes literals

**String literals**

Ordinary strings are delimited by double quotes `"…"` or single quotes `'…'`.
Both quote styles behave identically and never interpolate (no raw strings, no
multi-line strings; formatted strings are separate literals described below).

Supported escape sequences inside a string:

| Escape | Meaning |
|---|---|
| `\n` | newline (U+000A) |
| `\t` | tab (U+0009) |
| `\r` | carriage return (U+000D) |
| `\0` | NUL (U+0000) |
| `\\` | backslash |
| `\"` | double quote |
| `\'` | single quote |

- Any other escape is a lex error: `unknown escape sequence '\X'`.
- An unescaped newline inside a string is a lex error:
  `unterminated string (newline in string)`.
- Reaching EOF before the closing quote (including after a trailing `\`) is a
  lex error: `unterminated string`, flagged as `is_eof`.

**Bytes literals**

A bytes literal is `b"..."` or `b'...'`: the lowercase letter `b` immediately
followed by a quote (with no whitespace) starts a bytes literal; identifier
`b` elsewhere remains an ordinary identifier. It evaluates to a `bytes` value
(§4.12).

- Raw source characters inside a bytes literal must be printable ASCII
  (U+0020–U+007E). A raw non-ASCII character is a lex error:
  `non-ASCII character in bytes literal (use \xNN escapes)`; a raw control
  character (other than newline) is a lex error:
  `control character in bytes literal (use an escape)`.
- Supported escapes are `\n`, `\t`, `\r`, `\0`, `\\`, `\"`, `\'` (same
  meanings as in string literals) plus `\xNN`, where `NN` is exactly two
  hexadecimal digits (upper or lower case), denoting the byte with that
  value.
- `\x` not followed by two hexadecimal digits is a lex error:
  `invalid hex escape in bytes literal (expected two hex digits)`. Any other
  escape is `unknown escape sequence '\X'`.
- A raw newline inside a bytes literal is a lex error:
  `unterminated bytes literal (newline in bytes literal)`. Reaching EOF before
  the closing quote (including after a trailing `\`) is a lex error:
  `unterminated bytes literal`, flagged as `is_eof`.
- `\xNN` escapes are not valid in ordinary string literals, and `\u` escapes
  are not valid in bytes literals.

**Formatted string literals**

A formatted string literal is `f"..."` or `f'...'`: the lowercase letter `f`
immediately followed by a quote (with no whitespace) starts a formatted
string; identifier `f` elsewhere remains an ordinary identifier. It evaluates
to a `string` value by concatenating literal text with the Display formatting
(§4.7) of each interpolated expression:

```levitas
name = "ada"
print(f"Hello, {name}! {1 + 2}")   // Hello, ada! 3
print(f"{{literal braces}}")       // {literal braces}
```

- Literal text supports the same escapes as ordinary string literals
  (`\n`, `\t`, `\r`, `\0`, `\\`, `\"`, `\'`); any other escape is
  `unknown escape sequence '\X'`. `\xNN` and `\u` escapes are not supported in
  formatted strings.
- `{{` and `}}` in literal text produce one literal `{` or `}`. A single `{`
  starts an interpolation; a single `}` outside an interpolation is a parse
  error: `unmatched '}' in formatted string (use '}}' for a literal brace)`.
- An interpolation is `{` expression `}`. The text between the braces is lexed
  and parsed as one complete Levitas expression using the normal rules
  (whitespace allowed; strings, bytes literals, nested formatted strings,
  calls, indexing, map/record/enum construction literals, `if` expressions,
  `match` expressions, and lambdas are all allowed). Matching the closing `}`
  respects nested `()`, `[]`, `{}` of expressions and nested string/bytes
  literals; braces inside the expression are ordinary expression braces and
  are not doubled. The `{{` / `}}` escapes apply only to literal text outside
  interpolations. An interpolation with no expression (`{}`) is a parse error:
  `empty interpolation in formatted string`.
- A formatted string literal cannot span source lines; a raw newline anywhere
  before the closing quote is a lex error
  `unterminated formatted string (newline in formatted string)`, and EOF
  before the closing quote is `unterminated formatted string` (flagged
  `is_eof`). An interpolation that reaches the closing quote or EOF before its
  closing `}` is a parse error: `unterminated interpolation in formatted
  string`.
- Expressions are evaluated **left to right, exactly once**, interleaved with
  the literal text, when the formatted string is evaluated. Each value is
  converted with Display formatting (`string(value)`): strings are inserted
  raw without quotes, numbers use §4.6, and containers, bytes, functions,
  records, enums, and other values use their §4.7 Display text. Errors raised
  by an interpolated expression propagate normally.
- There are no format specifications, conversion flags, alignment/width
  fields, or debug specifiers in formatted strings (§14.2); `{expr}`
  interpolates Display output only. `b"..."` bytes literals never interpolate.
- A formatted string literal is not a literal pattern for `match` (§6.6); only
  plain string and bytes literals are literal patterns.

### 2.7 Operators and punctuation

```
=   +=  -=  *=  /=  %=  **=   =>      .   ,   :   ;
+   -   *   **  /   %   &   |   ^   ~   <<  >>
and or not                       (   )   [   ]   {   }
==  !=  <   <=  >   >=
```

Notes:

- `**` is power and `**=` is power-assign. `*=` is not confused with `**`.
- `!` alone is **not** an operator: it is a lex error
  `unexpected character '!' (use 'not' for negation, '!=' still works)`.
  `!=` is a valid token.
- `&`, `|`, `^`, `~`, `<<`, and `>>` are bitwise operators on
  integer numbers (§5.2); `and`, `or`, and `not` remain boolean operators.
- Any other unrecognized character (including `@`, `#`, `$`, `?`, backtick,
  non-ASCII symbols) is `unexpected character 'X'`.
- The lexer always appends a single `Eof` token at the end of input.

### 2.8 Lex error format

`LexError` carries `msg`, `line`, `col`, and `is_eof`. Its display form is
`line:col: msg`. `is_eof` is true only for unterminated block comments and
unterminated string/bytes/formatted-string literals (including
terminated-by-EOF escapes and interpolations); false otherwise.

---

## 3. Grammar

The following EBNF is descriptive of the recursive-descent parser. Whitespace
and comments may appear between any two tokens.

```ebnf
program        := statement* EOF ;

block          := '{' ( ';'* statement )* ';'* '}' ;
;; Semicolons are ignored everywhere between statements.

statement      := fn_def
                | record_decl
                | enum_decl
                | if_stmt
                | while_stmt
                | for_stmt
                | try_stmt
                | throw_stmt
                | return_stmt
                | 'break'
                | 'continue'
                | assignment
                | expression_stmt
                | ';' ;

fn_def         := [ 'async' ] 'function' IDENT '(' param_list? ')' block ;
;; Only when 'function' (optionally preceded by 'async') is immediately
;; followed by IDENT.

record_decl    := 'record' IDENT '{' field_list? '}' ;
;; Only at the top level of a program or module (not inside blocks/functions).
field_list     := IDENT ( ',' IDENT )* ','? ;

enum_decl      := 'enum' IDENT '{' enum_variant ( ',' enum_variant )* ','? '}' ;
;; Only at the top level of a program or module. At least one variant; variant
;; names unique in the enum; field names unique in a variant.
enum_variant   := IDENT ( '{' field_list? '}' )? ;

param_list     := param ( ',' param )* ','? ;
param          := IDENT ( '=' expr )? ;
;; Parameters with defaults must follow required parameters (parser error:
;; `required parameter 'b' cannot follow parameter 'a' with a default value`).
;; Parameter names must be unique (`duplicate parameter 'a'`).

if_stmt        := 'if' expr block ( 'elif' expr block )* ( 'else' if_stmt | 'else' block )? ;
;; `elif cond block` is exactly equivalent to `else if cond block`.

while_stmt     := 'while' expr block ;

for_stmt       := 'for' for_pattern 'in' expr block ;
for_pattern    := IDENT | list_literal ;   ;; list literal must contain only
                                           ;; identifiers / nested list literals

return_stmt    := 'return' ( expr )? ;     ;; value only if on the SAME line
                                           ;; as 'return' and can start an expr

try_stmt       := 'try' block catch_clause? finally_clause? ;
catch_clause   := 'catch' IDENT? block ;
finally_clause := 'finally' block ;
;; A try statement requires at least one of catch_clause or finally_clause.
throw_stmt     := 'throw' expr ;

assignment     := target assign_op expr ;
assign_op      := '=' | '+=' | '-=' | '*=' | '/=' | '%=' | '**=' ;
target         := variable | postfix_expr      ;; postfix must parse as Index/Get
                | list_literal                 ;; only for '=', pattern of names

expression_stmt := expr ;

expr           := or_expr ;

or_expr        := and_expr ( 'or' and_expr )* ;
and_expr       := not_expr ( 'and' not_expr )* ;
not_expr       := 'not' not_expr | comparison ;
comparison     := bit_or ( ( '==' | '!=' | '<' | '<=' | '>' | '>=' | 'in' ) bit_or )? ;
;; Non-associative: a second comparison/equality/membership operator without
;; parentheses is a parse error.
bit_or         := bit_xor ( '|' bit_xor )* ;
bit_xor        := bit_and ( '^' bit_and )* ;
bit_and        := shift ( '&' shift )* ;
shift          := term ( ( '<<' | '>>' ) term )* ;
term           := factor ( ( '+' | '-' ) factor )* ;
factor         := unary ( ( '*' | '/' | '%' ) unary )* ;
unary          := ( '-' | '~' | 'await' ) unary | power ;
power          := postfix ( '**' unary )? ;     ;; right-associative
postfix        := primary postfix_op* ;
postfix_op     := '(' arg_list? ')'
                | '[' expr ']'
                | '[' slice ']'
                | '.' IDENT ;
arg_list       := arg ( ',' arg )* ','? ;
arg            := expr | IDENT '=' expr ;
;; A keyword argument is IDENT '=' expr. Positional arguments must precede
;; keyword arguments; keyword names must be unique in one call.
slice          := [ expr ] ':' [ expr ] [ ':' [ expr ] ] ;

primary        := NUMBER | STRING | BYTES | FSTRING | 'true' | 'false' | 'none'
                | function_expr
                | arrow_function
                | construct_literal
                | match_expr
                | '(' expr ')'
                | '[' ( expr ( ',' expr )* ','? )? ']'
                | '{' ( expr ':' expr ( ',' expr ':' expr )* ','? )? '}'
                | if_expr ;

;; BYTES is a bytes literal (b"..." / b'...'); FSTRING is a formatted string
;; literal (f"..." / f'...') (§2.6).

function_expr  := [ 'async' ] 'function' IDENT? '(' param_list? ')' block ;

arrow_function := [ 'async' ] IDENT '=>' expr
                | [ 'async' ] '(' param_list? ')' '=>' expr ;
;; 'async' is only valid before 'function' or an arrow lambda. 'await' is
;; only valid at top level or inside an async function (not inside a
;; synchronous function/lambda nested in them, and not in parameter default
;; expressions); violations are parse errors (§6.7, §11.3).

construct_literal := IDENT ( '.' IDENT )* '{' ( record_field ( ',' record_field )* ','? )? '}' ;
record_field   := IDENT ':' expr ;
;; Record literal or enum variant literal (§4.10, §4.11): the head is evaluated
;; first; when the path before the last segment is an enum type value, the
;; last segment names a variant. Not recognized in a block-header expression
;; position (`if`/`while` condition, `for` iterable, `match` scrutinee,
;; `if`-expression condition); wrap it in parentheses there (§3.1, §3.3).

if_expr        := 'if' expr '{' expr '}' ( 'elif' expr '{' expr '}' )*
                  ( 'else' if_expr | 'else' '{' expr '}' )? ;
;; `elif` is `else if` sugar; the else branch is optional and evaluates to none.

match_expr     := 'match' expr '{' match_arm+ '}' ;
;; At least one arm. The `{` after the scrutinee opens the arm list; a
;; construction or map literal at the start of the scrutinee needs parentheses.
match_arm      := pattern ( 'if' expr )? '=>' arm_body ;
arm_body       := expr | block ;
;; A block arm body evaluates to none (§6.6). Arms are separated like
;; statements: a newline (or `;`) ends an arm once its body is complete.
pattern        := '_'
                | IDENT
                | 'none' | 'true' | 'false'
                | NUMBER | STRING | BYTES
                | '-' NUMBER
                | variant_pattern ;
variant_pattern := IDENT ( '.' IDENT )+ ( '{' pattern_fields? '}' )? ;
pattern_fields := pattern_field ( ',' pattern_field )* ','? ;
pattern_field  := IDENT ( ':' pattern )? ;
;; In `pattern_field`, a bare IDENT is shorthand binding the field of that
;; name; omitted braces / empty braces on a variant pattern constrain no fields.
```

### 3.1 Statement termination and line sensitivity

Levitas uses **newline-aware statement termination**.

- A newline ends a statement once the preceding tokens form a complete
  statement/expression.
- **Ignored newlines:** newlines inside `(...)`, `[...]`, and expression `{...}`
  (map and construction literals) are whitespace and do not terminate
  statements. Newlines inside block comments do not terminate statements.
  Newlines inside block `{...}` bodies (and match arm lists) separate
  statements or arms normally.
- **Explicit continuation:** a statement continues onto the next line when the
  current line ends with a token that requires a right operand or continuation:
  - binary/bitwise operators: `+`, `-`, `*`, `/`, `%`, `**`, `==`, `!=`, `<`,
    `<=`, `>`, `>=`, `in`, `&`, `|`, `^`, `<<`, `>>`, `and`, `or`;
  - prefix operators `not` and `await` (and unary `-`/`~` cannot end a
    complete expression);
  - assignment operators `=`, `+=`, `-=`, `*=`, `/=`, `%=`, `**=`;
  - `,`, `.`, `=>`, and `:` inside a map literal;
  - an opening delimiter `(`, `[`, or `{` whose closing delimiter has not yet
    been reached (covered by the ignored-newlines rule).
- **Fluent chains:** a `.name` or `.name(...)` beginning a new line continues
  the previous expression:
  ```levitas
  s = raw
      .strip()
      .lower()
  ```
  This is unambiguous because a bare `.ident` cannot start a statement (`.5`
  is a number literal).
- **`elif`, `else`, `catch`, and `finally`:** `elif` and `else` / `else if`
  may begin a new line after the closing `}` of an `if`/`elif` block; `catch`
  and `finally` may begin a new line after the closing `}` of a `try`/`catch`
  block.
- **Block opening:** a construct that expects a block may place its `{` on the
  next line after the header (`if cond`, `elif cond`, `while cond`, `for ...`,
  `match value`, `function` headers, `else`, `try`, `catch e`, `finally`).
- **Match arms:** arms are newline-terminated like statements: once an arm's
  `pattern [if guard] => body` is complete, a newline (or optional `;`) ends
  the arm and the next pattern begins on the next line. A trailing `=>` at the
  end of a line continues with the body on the next line. In an arm body, a
  `{` immediately after `=>` opens a block arm body, not a map literal;
  parenthesize a map literal arm body: `_ => ({})`.
- **Construction literals and blocks:** in a block-header expression position
  — the condition of `if` or `while`, the iterable of `for`, the scrutinee of
  `match`, or the condition of an `if` expression — a `{` following an
  identifier or dotted name opens the block, not a construction literal. A
  construction literal (record or enum variant) or map literal used at the
  start of such an expression must be parenthesized:
  `if (Point { x: 1 }).ok { ... }`, `match (Shape.Circle { radius: 1 }) { ... }`.
  Elsewhere construction literals need no parentheses.
- **No implicit postfix continuation across lines:** a `(` or `[` starting a
  new line does **not** continue the previous expression.
  - `a` then `(b)` on the next line is two statements (an expression statement
    `a`, then `(b)`), not a call `a(b)`.
  - `x = y` then `[a] = pair` on the next line is two statements
    (`x = y`, then destructuring assignment `[a] = pair`), not `x = y[a]`.
  - `f()` then `[0]` on the next line is two statements, not indexing `f()[0]`.
- **Leading operators do not continue a line:** putting a binary operator at
  the start of the next line (`a` newline `+ b`, `a` newline `and b`) starts a
  new statement; place the operator at the end of the previous line or wrap the
  expression in parentheses. (`a` newline `- b` is two statements; the second
  is unary negation `-b`.)
- **Semicolons** remain optional statement separators on the same line and are
  otherwise skipped.
- **`return` value rule:** `return` takes a value only if the next token is on
  the *same line* as `return` and the token can start an expression
  (`can_start_expr`). A value may **not** start with `while`, `for`, `return`,
  `break`, `continue`, `elif`, `else`, `}`, `;`, or EOF.
  `return if cond { a } else { b }`, `return match x { ... }`, and
  `return function() { ... }` **are** allowed because `if`, `match`, and
  `function` can start an expression. `return` followed by a newline returns
  `none`.
- `if`, `elif`, `while`, `for`, `else`, and `function` **statements** always use
  braced blocks. There is no standalone block statement: `{ ... }` in
  expression position is a map literal.

### 3.2 Statement details

- **Function definition statement** `function name(params) { body }` or
  `async function name(params) { body }`: recognized only when `function` (or
  `async function`) is followed by an identifier. Defines `name` in the
  current binding scope (innermost function frame's locals, or globals at top
  level) as a function value that captures visible locals by value.
  If `function` is not followed by an identifier in statement position, it is
  parsed as an expression statement containing a function expression (value
  discarded unless used). Async function definitions obey §6.7.
- **Record declaration statement** `record Name { field1, field2 }`: allowed
  only as a direct top-level statement of a program or module (and in the REPL
  root module); inside a function or any nested block it is a parse error
  (`record declarations are only allowed at the top level`). Field names are
  comma-separated identifiers with an optional trailing comma and must be
  unique (`duplicate field 'x' in record Name`, a parse error). The
  declaration binds `Name` in the module's top-level bindings to a first-class
  record type value (§4.10). Like other top-level bindings it is exported
  under the §9.3 visibility rules and may be reassigned or replaced by a later
  top-level declaration.
- **Enum declaration statement** `enum Name { Variant, Variant { field1, field2 } }`:
  allowed only as a direct top-level statement of a program or module (and in
  the REPL root module); inside a function or any nested block it is a parse
  error (`enum declarations are only allowed at the top level`). At least one
  variant is required (`enum declaration must declare at least one variant`).
  Variants are comma-separated identifiers with an optional trailing comma;
  each is either nullary (`Empty`) or carries a field list (`Circle { radius }`,
  `Rect { width, height }`, `Empty {}`). Variant names must be unique
  (`duplicate variant 'V' in enum Name`); field names must be unique within a
  variant (`duplicate field 'f' in variant Name.V`); all are parse errors. The
  declaration binds `Name` in the module's top-level bindings to a first-class
  enum type value (§4.11). Like other top-level bindings it is exported under
  the §9.3 visibility rules and may be reassigned or replaced by a later
  top-level declaration.
- **`if` statement:** `elif cond { ... }` is exactly equivalent to
  `else if cond { ... }`, and both may be mixed in one chain. Each condition is
  evaluated only when all previous conditions were falsy. Conditions use
  truthiness. Chained blocks share one closing `}` (C/JS style).
- **`match` statement:** `match value { ... }` used as a statement is the
  match expression (§3.3, §6.6) with its result discarded. Arm bodies may be
  expressions or blocks; a block arm executes statements and evaluates to
  `none`.
- **`for` statement:** supports `for x in iterable { }` and destructuring
  patterns `for [a, b] in iterable { }`, including arbitrarily nested list
  patterns `for [a, [b, c]] in iterable { }`. The pattern after `for` is
  parsed as a single list literal (or identifier) so the loop's `in` is not
  consumed as the membership operator. The iterable may be a list, map,
  string, bytes, or iterator host value (§6.1, §10.3, §4.12). Invalid pattern
  syntax produces `invalid loop pattern (expected a name or [names])` (line =
  pattern token line, col 1 in the error object).
- **`break` / `continue`:** allowed syntactically anywhere; runtime errors if
  not inside a loop (see §6.2).
- **`try` / `catch` / `finally`:** `try` must have at least one `catch` or
  `finally` clause. The `catch` binding is optional: `catch e { ... }` binds
  the caught error value to `e` in the current function frame; `catch { ... }`
  discards it. `finally` always runs on every exit path (normal completion,
  thrown/raised error, `return`, `break`, `continue`). Control flow executed
  inside `finally` overrides any pending completion. Errors raised in a `catch`
  body are not caught by the same `catch`; errors raised in `finally` replace
  any pending error/control flow.
- **`throw`:** `throw expr` raises an error. The operand must be an `error`
  value (re-raised unchanged) or a string (wrapped into an `error` with kind
  `"user"`); throwing any other value is a runtime error. `throw` is a
  statement, not an expression.
- **Error values:** runtime failures and `throw` produce error values:
  `type(e) == "error"`, `string(e)` is the message, and `e.message` (string)
  and `e.kind` (string category, e.g. `"type"`, `"index"`, `"key"`,
  `"zero_division"`, `"undefined"`, `"arity"`, `"immutable"`, `"io"`,
  `"host"`, `"parse"`, `"value"`, `"user"`, `"task"`, `"channel"`,
  `"cancelled"`) are read-only. Error values are immutable and compare
  structurally by `(kind, message)` (§4.4).
- **Assignment statement:** an expression parsed first; if the following token
  is an assignment operator it becomes an assignment. Allowed targets:
  - a variable (`x`);
  - an index or attribute chain (`a[i]`, `a.b`, `a[0].b[i]`, ...); the
    parser accepts any syntactically Index/Get expression, but at runtime the
    chain must be rooted at a variable (see §6.5);
  - a list literal of names/nested list literals, **only with plain `=`**
    (destructuring assignment).
  Otherwise the parser reports `invalid assignment target`.
  Compound assignment operators are `+=`, `-=`, `*=`, `/=`, `%=`, `**=`.
  Assignment is a statement and does not produce a value.
- **Expression statement:** evaluates an expression and discards its value
  (except in the REPL, where the final expression statement's value is
  displayed; see §12.3).

### 3.3 Expression details

- **Precedence, lowest to highest:**
  1. `or` (left-associative, short-circuiting)
  2. `and` (left-associative, short-circuiting)
  3. `not` (prefix, right-recursive; binds **looser** than comparisons, so
     `not a == b` means `not (a == b)`)
  4. `==`, `!=`, `<`, `<=`, `>`, `>=`, `in` (**non-associative**: all share
     one precedence level, and chaining requires parentheses)
  5. `|` (left-associative)
  6. `^` (left-associative)
  7. `&` (left-associative)
  8. `<<`, `>>` (left-associative)
  9. `+`, `-` (left-associative)
  10. `*`, `/`, `%` (left-associative)
  11. Unary `-`, `~`, and `await` (prefix, right-recursive; `**` binds
      **tighter** than unary on its left, so `-2 ** 2` is `-(2 ** 2) = -4`, while
      unary binds tighter than `**` on its right, so `2 ** -1` is `2 ** (-1)`;
      `--x` is allowed; `~` is bitwise NOT and requires an integer; `await`
      waits for a task value, §6.7)
  12. `**` (right-associative: `2 ** 3 ** 2 = 2 ** (3 ** 2) = 512`; its right
      operand is parsed as unary, so `2 ** -1` is valid)
  13. Postfix: calls, indexing/slicing, `.name` attribute access (left-to-right
      chaining, e.g. `f(x)[0].name.y`)
  14. Primary literals, grouping, lists, maps, functions/lambdas, if-expressions,
      match-expressions

  Note: there is **no unary plus** (`+5` is a parse error) and no ternary
  `?:` operator (use `if`-expression). `not` is the only word boolean unary
  operator; `await` is a prefix task-wait operator. Comparison operators do
  not chain: `1 < 2 < 3`, `a == b == c`, `a < b == c`, and `x in ys in zs` are
  syntax errors; write `(a < b) == c` or combine with `and`.
- **`if` expression:** `if cond { expr } elif cond { expr } else { expr }`
  (`elif` is equivalent to `else if`). Each branch contains exactly **one
  expression** (not a statement block; no semicolons). The `else` chain is
  optional; a missing `else` evaluates to `none`. Conditions are evaluated in
  order only until one is truthy; only the selected branch's expression is
  evaluated.
- **`match` expression:** `match scrutinee { pattern [if guard] => body ... }`
  (§6.6). The scrutinee is evaluated once; arms are tested top to bottom and
  the first matching arm whose guard (if any) is truthy is selected. An arm
  body is an expression or a `{ ... }` block; a block arm evaluates to `none`
  (blocks never produce values in Levitas — use an expression arm to produce a
  value). At least one arm is required (`match requires at least one arm`).
  A match with no matching arm raises a catchable runtime error. `match` may
  appear wherever an expression may (`x = match ...`, `return match ...`); the
  block-header rule of §3.1 applies to its scrutinee.
- **Function expressions:** `[async] function [name](params) { body }`. The
  name is optional. A named function expression binds its own name inside its
  call frame (usable for recursion) but does **not** define that name in the
  enclosing scope. An `async` function expression is an async function
  (§6.7).
- **Arrow functions (lambdas):** `[async] x => expr`, `[async] (p1, p2 =
  default) => expr`, or `[async] () => expr` (zero or more parameters,
  optional trailing comma, optional default values; `async` marks an async
  arrow function, §6.7). The body is a single expression, desugared
  to `{ return expr }`; arrows have no block body, so a multi-statement
  callback is written as a function expression (`function() { ... }`). An
  arrow is recognized after `IDENT` immediately followed by `=>`, or when a
  parenthesized parameter list is immediately followed by `=>` (matching
  parentheses are scanned; only the matching `)` followed by `=>` triggers
  arrow parsing); `async` before either form marks it async. Parenthesized
  arrow parameters follow the parameter rules of §6.3 (identifiers with
  optional defaults, required before defaulted, unique names); the
  single-parameter form `x => expr` has no default.
- **`await` expressions:** `await expr` evaluates `expr` to a task value and
  waits for its completion (§6.7). `await` is permitted in top-level code
  (script, module, or REPL) and inside async functions, including nested
  blocks and expressions; it is a parse error inside a synchronous function
  or lambda or in any parameter default expression.
- **List literals:** `[a, b, c]`, empty `[]`, optional trailing comma.
- **Map literals:** `{k: v, ...}`, empty `{}`, optional trailing comma. Keys
  are arbitrary expressions evaluated left-to-right; duplicate equal keys keep
  the first key's position and take the last value.
- **Bytes literals:** `b"..."` / `b'...'` produce `bytes` values (§2.6,
  §4.12).
- **Formatted string literals:** `f"..."` / `f'...'` evaluate to a `string`
  (§2.6). They are expressions, not literal patterns.
- **Call arguments:** `f(a, b)`, zero or more arguments, optional trailing
  comma. A keyword argument has the form `name = expr` and must follow all
  positional arguments: `f(1, timeout=30, retries=2)`. Keyword arguments may
  be listed in any order relative to each other, each keyword name may appear
  at most once (`duplicate keyword argument 'timeout'`), and no positional
  argument may follow a keyword argument (`positional argument follows keyword
  argument`) — both are parse errors. Whether a callee accepts keyword
  arguments is decided at call time (§6.3).
- **Slicing:** `obj[start:stop]`, `obj[start:stop:step]`; any part may be
  omitted: `obj[:]`, `obj[start:]`, `obj[:stop]`, `obj[::step]`,
  `obj[start::step]`, `obj[::]`. `obj[expr]` without a colon is indexing.
- **Construction literals:** `Head { field: value, ... }` constructs a record
  (§4.10) or an enum variant (§4.11). Examples: `Point { x: 1, y: 2 }`,
  `shapes.Point { x: 1, y: 2 }`, `Shape.Circle { radius: 2 }`,
  `shapes.Shape.Circle { radius: 2 }`. Keys are static identifiers; initializer
  expressions are evaluated left-to-right in source order; each required field
  must appear exactly once, in any order, with an optional trailing comma; the
  result stores fields in declaration order. Head resolution:
  - If the dotted head has two or more segments and the path before the last
    segment evaluates to an **enum type value**, the last segment names a
    variant and the literal constructs that variant. Errors:
    `enum Name has no variant 'V'`, `missing field 'f' for variant Name.V`,
    `variant Name.V has no field 'f'`, `duplicate field 'f' in variant Name.V`.
    A zero-field variant may be written either as the bare value `Color.Red`
    or with empty braces `Color.Red {}`.
  - If that prefix evaluates to a **record type value**, the head is invalid:
    `record type Name has no variants`.
  - Otherwise the whole dotted head is evaluated as an ordinary expression and
    must yield a record type value; an enum type value gives `enum type Name
    requires a variant name (write Name.Variant { ... })`, and any other value
    gives `cannot construct record from REPR (type TYPE)`. Record construction
    errors: `missing field 'y' for record Point`, `record Point has no field
    'z'`, `duplicate field 'x' in record Point`.
  Construction literals are not recognized directly in block-header expression
  positions (§3.1); parenthesize them there:
  `if (Point { x: 1 }).ok { ... }`,
  `match (Shape.Circle { radius: 1 }) { ... }`.
- **Attribute access:** `obj.name` requires `name` to be an identifier.
  `obj.name` as the direct callee of a call (`obj.name(args)`) is dispatched
  as a method call; otherwise it reads a map key, a record field, or a nullary
  enum variant on an enum type value (§5.5).

---

## 4. Values and Types

### 4.1 Type summary

| Type | `type()` result | Literal / construction | Mutable? |
|---|---|---|---|
| None | `"none"` | `none` | n/a |
| Bool | `"bool"` | `true`, `false` | n/a |
| Number | `"number"` | numeric literals, arithmetic | n/a (immutable) |
| String | `"string"` | `"…"`, `'…'` | immutable |
| Bytes | `"bytes"` | `b"…"`, `b'…'`, `bytes(x)` (§2.6, §4.12) | mutable through places (COW) |
| List | `"list"` | `[...]` | mutable through places (COW) |
| Map | `"map"` | `{k: v, ...}` | mutable through places (COW) |
| Function | `"function"` | `function…`, `… => …` | immutable value |
| Builtin | `"function"` | resolved identifier | immutable value |
| Record | declared name, e.g. `"Point"` | `Name { field: value, ... }` (§4.10) | mutable through places (COW) |
| Record type | `"type"` | binding created by a `record` declaration (§4.10) | immutable value |
| Enum | declared name, e.g. `"Shape"` | `Type.Variant { field: value, ... }` or `Type.Variant` (§4.11) | immutable value |
| Enum type | `"type"` | binding created by an `enum` declaration (§4.11) | immutable value |
| Task | `"task"` | result of calling an async function/async method or `std.task.scope`, `std.task.shield`, `std.isolate.spawn` (§6.7, §10.7) | shared handle (one-shot state) |
| Channel | `"channel"` | `std.channel.channel(...)` (§10.7) | shared handle (thread-safe queue) |

- Builtin functions are values (`Value::Builtin(name)`) with `type()` equal to
  `"function"`. They print as `<builtin name>`; user functions print as
  `<fn name>` (named) or `<function>` (anonymous).

Additional value types: `error` (type `"error"`, §3.2), `cell` (type
`"cell"`, §10.5), `host` (type `"host"`, §10.3), `module` (type
`"module"`, §9.4), and the runtime shared handles `task` and `channel`
(§6.7, §10.7). Records, record types, enums, and enum types are described
in §§4.10–4.11 and included in the table above.

**Number subtypes (Lua-style, decided):** `number` unifies exact signed 64-bit
integers (`i64`) and IEEE-754 doubles (`f64`). `type(1)` and `type(1.0)` both
return `"number"`. Integer/float equality and ordering are exact and never
convert an `i64` to `f64` for comparison (§4.4, §4.5); whole-number floats in
the `i64` range hash identically to the equal integer in map keys (§4.8).
`/` always produces a float (§5.2).

### 4.2 Truthiness

Only two values are falsy:

- `false`
- `none`

Everything else is truthy, including `0`, `0.0`, `""`, `[]`, `{}`, bytes,
records, record type values, enum values, enum type values, functions,
builtins, errors, cells, host values, tasks, channels, and module namespaces
(Lua-like truthiness).

Used by: `if`/`while` conditions, `if` expressions, `and`, `or`, `not`,
`boolean()`.

### 4.3 Value semantics / copy-on-write

- Every value is represented by a cheaply cloned handle; `Rc` makes mutation
  copy-on-write (`Rc::make_mut`): a list, map, record, or bytes is cloned only
  if its handle is currently shared.
- Assigning a variable, passing an argument, returning a value, storing into a
  container, and capturing a variable all copy the handle. Therefore:
  ```levitas
  a = [1, 2]
  b = a
  b.append(3)      // b is [1, 2, 3]; a is still [1, 2]
  b[0] = 99        // a is still [1, 2]
  ```
- Nested structures behave the same way through **places**: mutating
  `a[0].append(x)` or `a[0][1] = v` first path-copies every shared ancestor on
  the path from the root variable, so no other alias observes the change.
- `x.copy()` returns a handle clone (same value; later mutation through either
  variable copies due to sharing). There is no structural deep-copy operation
  needed or exposed; equality is structural.
- Strings, error values, and enum values are completely immutable; there is no
  in-place string/error/enum mutation.
- **Explicit shared handles:** `cell`, `task`, and `channel` values and
  `host` values are shared handles, not copy-on-write containers. Assigning,
  passing, capturing, or calling `copy()` on a cell/task/channel copies the
  handle to the same shared object; `c.set(v)` mutates the cell's interior and
  is visible through every alias (§10.5), a task's state is shared by all
  handles to it (§6.7), and a channel's queue is shared by all handles to it
  (§10.7). Host values follow §10.4. Copying a list or map that contains a
  cell/task/channel/host handle copies only the container; the handle still
  points to the same shared object.

### 4.4 Equality (`==`, `!=`)

`==` compares values structurally; values of different types are never equal
(except that all function/builtin values report type `function`):

- `none == none` is true.
- `bool`: by value.
- `number`: **exact mixed integer/float equality.** Integer vs integer compares
  exact `i64` values; float vs float uses IEEE equality (`-0 == 0` true,
  `NaN != NaN`). An integer `i` equals a float `f` if and only if `f` is
  finite, integral (`f.fract() == 0.0`), lies in
  `[-9223372036854775808.0, 9223372036854775808.0)` (i.e. `[-2^63, 2^63)`),
  and `f as i64 == i`. Never compare by casting `i64` to `f64`: that would
  make `9007199254740993 == 9007199254740992.0` true and break transitivity
  and map keys.
- `string`: by content.
- `bytes`: by content — same byte sequence. Bytes are never equal to a
  string, list, or other type, even with identical-looking content.
- `list`: same length and element-wise equal (recursively).
- `map`: same number of pairs and every key of the left map has an equal key in
  the right map with an equal value (**order-insensitive**). Keys that are or
  contain NaN are rejected (§4.8), so key matching is reflexive and uses the
  same numeric equality as above (so `1` and `1.0` are the same key).
- `record`: structurally — same record type (same declaration, §4.10) and
  field-wise equal values (recursively). A record is never equal to a map,
  list, enum, or a record of another declaration, even with identical fields.
- `record type`: handle identity — equal only when both refer to the same
  declaration (`Rc::ptr_eq`); `copy()` returns the same type value.
- `enum`: structurally — same enum type (same declaration, §4.11), same
  variant, and field-wise equal values (recursively). An enum value is never
  equal to a value of another variant or declaration, a record, a map, or a
  list, even with identical fields.
- `enum type`: handle identity — equal only when both refer to the same
  declaration (`Rc::ptr_eq`); `copy()` returns the same type value.
- `task`: handle identity — equal only when both handles refer to the same
  task; `copy()` returns the same task handle (§6.7).
- `channel`: handle identity — equal only when both handles refer to the same
  channel; `copy()` returns the same channel handle (§10.7).
- `cell` and `host`: handle identity (by default for host values) as
  described in §§10.4–10.5.
- `error`: structurally by `(kind, message)` (§3.2).
- `function`: **reference identity** (`Rc::ptr_eq`). Only aliases/copies of the
  exact same function value are equal; two separately evaluated function
  expressions are not equal even with identical bodies. `copy()` returns the
  same reference, so `f == f.copy()` is true.
- `builtin`: equal when the builtin names are equal (e.g. two lookups of
  `print` are equal).
- `cell`: handle identity (`Rc::ptr_eq`); `c == c.copy()` is true and two
  separately created cells are never equal, even with equal contents.
- `host`: identity by default; immutable value-like host types may opt into
  value equality consistently with map keys (§10.3).
- `module`: namespace identity (§9.4).
- `!= ` is the negation of `==`.
- Map keys may be any value except a value that is or contains NaN, and are
  compared using this same equality.

### 4.5 Ordering (`<`, `<=`, `>`, `>=`, `min`, `max`, `sort`)

- Only `number` vs `number`, `string` vs `string` (lexicographic by Unicode
  scalar order), and `bytes` vs `bytes` (lexicographic by byte value 0–255)
  are comparable. Comparing any NaN raises `cannot compare NaN`.
- Mixed integer/float ordering is exact and does not convert `i64` to `f64`
  (so huge integers order correctly against floats, consistent with §4.4).
- Any other type combination raises `cannot compare TYPE and TYPE` (records,
  enums, and record/enum type values are not orderable).
- Comparison, equality, and membership operators are **non-associative**
  (§3.3): `1 < 2 < 3`, `a == b == c`, `a < b == c`, and `x in ys in zs` are
  syntax errors requiring parentheses. There is no chained-comparison
  semantics.

### 4.6 Number formatting

`format_number`:

- Exact integer values (the `i64` subtype) format as decimal integers with no
  decimal point.
- Float `0.0` (including `-0.0`) formats as `"0"`.
- Finite floats with an integral value format without a trailing `.0`
  (`4 / 2` is float `2.0` and prints `2`; `string(1.0) == "1"`).
- Other floats format with Rust's `Display` for `f64` (shortest round-trip
  decimal representation; `inf`, `-inf`, `NaN` as printed by Rust).

### 4.7 Display vs repr

**Display** (used by `print`, `string()`, formatted-string interpolation
`f"{x}"`, `join()`, and top-level elements):

| Value | Display |
|---|---|
| `none` | `none` |
| `true` / `false` | `true` / `false` |
| number | `format_number(n)` |
| string | raw contents, no quotes |
| bytes | repr form: `b"hi\n"`, `b"\x00\xff"` |
| list | repr form: `[elem, elem]` |
| map | repr form: `{key: value}` |
| named function | `<fn name>` |
| anonymous function | `<function>` |
| builtin | `<builtin name>` |
| record | repr form: `Point { x: 1, y: 2 }` |
| record type | `<record Point>` |
| enum value | repr form: `Shape.Circle { radius: 2 }`, `Color.Red` |
| enum type | `<enum Shape>` |
| task | `<task>` |
| channel | `<channel>` |

**Repr** (used inside containers and for REPL results):

- string: Rust debug quoting, e.g. `"hi"`, with escapes (`\"`, `\\`, `\n`,
  `\r`, `\t`, `\0`, `\u{...}` for other control characters as Rust
  `{:?}` produces);
- bytes: `b"` followed by each byte in order, then closing `"`: newline
  (0x0A), carriage return (0x0D), and tab (0x09) as `\n`, `\r`, `\t`;
  backslash (0x5C) as `\\`; double quote (0x22) as `\"`; other bytes in
  0x20–0x7E as the ASCII character; every other byte (0x00–0x1F, 0x7F,
  0x80–0xFF) as lowercase `\xNN`. Examples: `b"hi"`, `b"hi\n"`,
  `b"\x00\xff"`, `b""`. Display uses the same text;
- list: `[` + elements' repr joined by `", "` + `]`;
- map: `{` + `key_repr: value_repr` joined by `", "` + `}` (insertion order);
- record: `Name {` + `field: field_repr` pairs joined by `", "` in
  declaration order + `}` (with a single space after `{` and before `}`); a
  zero-field record renders as `Name {}`. Field values use repr, so strings
  are quoted, e.g. `Point { x: 1, y: 2 }`, `User { name: "ada" }`. Display
  uses the same text;
- enum value: `Name.Variant {` + `field: field_repr` pairs joined by `", "` in
  declaration order + `}` (with a single space after `{` and before `}`); a
  zero-field variant renders as `Name.Variant` with no braces. Field values
  use repr, so strings are quoted, e.g. `Shape.Circle { radius: 2 }`,
  `Color.Red`. Display uses the same text;
- all other types use Display.
- Examples: `[1, "a", none]`, `{"k": [1, 2]}`, `[]`, `{}`.
- `error`: Display is the message; Repr is a readable `error("KIND", "MESSAGE")`.
- `cell`: Display and Repr are always the atomic `<cell>`; they never descend
  into the cell's contents, so cycles such as `c.set([c]); print(c)` are safe.
- `host`: Display is declared by the host type (default `<host TYPE>`); Repr
  follows Display unless the type declares otherwise.
- `task`: Display and Repr are always `<task>` and never descend into task
  state or results.
- `channel`: Display and Repr are always `<channel>` and never descend into
  queued values.
- `module`: `<module DOTTED_NAME>` (§9.4).

### 4.8 Maps: insertion order

A map is an ordered list of `(key, value)` pairs.

- Iteration (`for k in map`), `keys()`, `values()`, `items()`, repr, and
  equality-agnostic storage all expose private **first-insertion order**.
- Replacing the value of an existing equal key **keeps that key's original
  position** (`map_insert`).
- Adding a new key appends it at the end.
- Duplicate keys in a map literal are folded left-to-right: the first
  occurrence fixes position, later values replace the value.
- **NaN keys are rejected.** A map key that is NaN, or is a list, map, record,
  or enum value containing NaN recursively (in any field), raises
  `cannot use NaN as a map key`. The check applies to map literals, index
  lookup/assignment, place mutation, membership (`in`), and every map method
  taking a key (`get`, `set`, `has`/`contains`, `pop`/`remove`). It is a deep
  scan performed only on key operations. Rejecting NaN keys keeps lookup
  deterministic and map equality reflexive. Records and enum values are valid
  keys when they contain no NaN; key equality follows §4.4 (declaration
  identity, plus variant and field equality for enums).
- **Bytes keys:** bytes values are always valid map keys; key equality and
  hashing use byte content (§4.4, §4.12).
- **Exact number keys:** a whole-number float in the `i64` range compares and
  hashes identically to its equal integer (§4.4), so `m[1]` and `m[1.0]` access
  the same entry.

### 4.9 Strings: Unicode

- String length, indexing, slicing, `find()`, and iteration operate on
  **Unicode scalar values (`char`)**, not bytes.
- A string index or iteration step yields a one-character string.
- `upper()`/`lower()` use Rust's full Unicode case mapping.

### 4.10 Records

Records are named, fixed-field data values with copy-on-write value semantics.
They are declared at the top level and constructed with a record literal
(§3.2, §3.3):

```levitas
record Point {
    x,
    y
}

p = Point { x: 1, y: 2 }
q = p
q.x = 3            // p is still Point { x: 1, y: 2 }
```

**Declaration and record type values**

- `record Name { a, b }` declares a record type and binds `Name` in the
  module's top-level bindings to a first-class **record type value**. Fields
  are comma-separated identifiers with an optional trailing comma; declaration
  order is field order. Field names must be unique within a declaration
  (`duplicate field 'a' in record Name` is a parse error). A record may have
  zero fields (`record Empty {}`).
- A record type value is an immutable first-class value: `type(Point) ==
  "type"`, it displays as `<record Name>`, compares by identity (two
  declarations are different types even with the same name and fields), is a
  valid map key, and `copy()` returns the same handle. It can be stored,
  passed, exported and imported (§9.3), stored in containers, and used as the
  head of a record literal.
- The declaration creates an ordinary top-level binding: it is exported from
  its module under the §9.3 visibility rules (`_Name` is private), and like
  other top-level bindings it may be reassigned or replaced by a later
  top-level declaration. Existing record values keep the type they were
  constructed with; nominal identity is the declaration (the type value), not
  the name.
- Record declarations are allowed only at the top level of a program or
  module (§3.2). Record types are nominal: two record values have the same
  type only when constructed from the same declaration.

**Construction**

- `TypeExpr { field: value, ... }` creates a record value (§3.3).
  `TypeExpr` is an identifier or dotted name path evaluating to a record type
  value (`Point { ... }`, `shapes.Point { ... }`, or a variable holding a type
  value). The head is evaluated first, then the field initializers
  left-to-right in source order.
- Every declared field must be given exactly once. Missing, unknown, and
  duplicate fields are errors (`missing field 'y' for record Point`, `record
  Point has no field 'z'`, `duplicate field 'x' in record Point`); fields are
  never defaulted and never implicitly created. Fields may be listed in any
  order; the value stores them in declaration order. A field value may be any
  Levitas value, including `none`.
- A record literal is not recognized directly at the start of a block-header
  expression (`if`/`while` condition, `for` iterable, `match` scrutinee,
  `if`-expression condition); parenthesize it there:
  `if (Point { x: 1 }).ok { ... }` (§3.1).

**Access, mutation, and value semantics**

- `p.x` reads the declared field `x`; reading an undeclared field raises
  `record Point has no field 'x'` (§5.5).
- `p.x = v` and compound forms (`p.x += v`) are ordinary place assignments
  (§6.5): they path-copy shared records and ancestors so aliases stay
  isolated, descend through nested containers and records (`p.pos.x = v`),
  and obey the read-only captured/imported binding rules like any place.
  Assigning an undeclared field raises `record Point has no field 'z'` — it
  never inserts a field.
- Records are COW values like lists and maps: assignment, argument passing,
  returns, storage, and closure capture copy the handle; mutation through a
  place clones the shared record (and any shared ancestors) first. Records
  hold no interior mutability and cannot create reference cycles by
  themselves; as ordinary values they add no GC or collector cost. A record
  that contains a shared handle (directly or through other values) can lie on
  a shared-handle cycle, so the scoped collector traces record fields like
  other containers when they are reachable from a shared handle (§10.4,
  §10.5).
- Records are pure data. They are always truthy, are not iterable,
  indexable, or sliceable, have no length, and are not orderable (`cannot
  iterate over Point`, `cannot index ...`, `length() of ... (type Point)`,
  `cannot compare Point and Point`). `p.copy()` returns a handle clone and is
  the only method record values accept; any other method raises `Point has no
  method 'NAME'` (§7.1). A function stored in a field is called as
  `(p.callback)(args)` or through a variable, never as `p.callback(args)`.
- `==` compares records structurally: same record type (same declaration) and
  field-wise equal values recursively (§4.4). A record is never equal to a
  map, list, enum, or a record of another declaration, even with identical
  fields.
  Records are valid map keys when they contain no NaN anywhere in their
  fields; key equality and hashing use type identity plus field values
  (§4.8).
- Display and Repr of a record are `Name { field: value, ... }` in declaration
  order with field values in repr form (strings quoted), for example
  `Point { x: 1, y: 2 }` and `User { name: "ada" }`; a zero-field record
  renders as `Name {}` (§4.7). `type(p)` returns the declared record name
  (for example `"Point"`); `string(p)` is the display form.

### 4.11 Enums

Enums (sum types) are named, tagged data values with copy-on-write value
semantics. Like records they are declared at the top level, constructed with a
brace literal, and are pure data:

```levitas
enum Shape {
    Circle { radius },
    Rect { width, height },
    Empty,
}

s = Shape.Circle { radius: 2 }
```

**Declaration and enum type values**

- `enum Name { a, b { x, y }, ... }` declares an enum type and binds `Name` in
  the module's top-level bindings to a first-class **enum type value**.
  Variants are comma-separated identifiers with an optional trailing comma, and
  at least one variant is required (`enum declaration must declare at least
  one variant` is a parse error). A variant is either nullary (`Empty`) or
  carries a field list (`Circle { radius }`; field lists are comma-separated
  identifiers with an optional trailing comma). Variant names must be unique
  within the declaration (`duplicate variant 'V' in enum Name`) and field names
  unique within a variant (`duplicate field 'f' in variant Name.V`); both are
  parse errors. Declaration order is variant order and field order.
- An enum type value is an immutable first-class value: `type(Color) ==
  "type"`, it displays as `<enum Color>`, compares by identity (two
  declarations are different types even with the same name and variants), is a
  valid map key, and `copy()` returns the same handle. It can be stored,
  passed, exported and imported (§9.3), placed in containers, and used to
  construct and read variants. Record type values and enum type values share
  the `"type"` type name but remain distinct kinds of type value.
- The declaration creates an ordinary top-level binding: it is exported from
  its module under the §9.3 visibility rules (`_Name` is private), and like
  other top-level bindings it may be reassigned or replaced by a later
  top-level declaration. Existing enum values keep the type they were
  constructed with; nominal identity is the declaration, not the name.
- Enum declarations are allowed only at the top level of a program or module
  (§3.2). Types are nominal: two enum values have the same type only when
  constructed from the same declaration. Enums may be recursive (`enum Tree {
  Leaf { value }, Node { left, right } }`); values are acyclic COW handles and
  need no forward declarations.

**Variants and construction**

- Variants belong to their enum type and are reached through attribute access
  on an enum type value: `Color.Red`, `Shape.Circle`. No variant name is added
  to module scope. Any expression path that yields the enum type value works:
  `E = Shape; E.Circle { radius: 2 }`, `shapes.Shape.Circle { radius: 2 }`
  (§9.4).
- A **nullary variant** is an ordinary enum value: `Color.Red` has type
  `"Color"` and no fields. A zero-field variant may also be written with empty
  braces (`Color.Red {}`), which constructs the same value.
- A **payload variant** is constructed with `Type.Variant { field: value,
  ... }` (§3.3). The head path before the variant name is evaluated first and
  must yield an enum type value, then field initializers are evaluated
  left-to-right in source order. Every declared field must be given exactly
  once; fields may be listed in any order and are stored in declaration order.
  Errors: `enum Name has no variant 'V'`, `missing field 'f' for variant
  Name.V`, `variant Name.V has no field 'f'`, `duplicate field 'f' in variant
  Name.V`. Fields are never defaulted and never implicitly created; a field
  value may be any Levitas value, including `none`.
- Reading a payload variant name without a construction literal
  (`f = Shape.Circle`) is an error: `variant Shape.Circle has fields;
  construct it with Shape.Circle { ... }`. Variant constructors are not
  first-class values; a nullary variant read yields its value.
- A construction literal whose head is an enum type value directly
  (`Shape { ... }`) raises `enum type Shape requires a variant name (write
  Shape.Circle { ... })`; a head whose prefix is a record type value
  (`Point.Circle { ... }`) raises `record type Point has no variants` (§3.3).

**Immutability and access**

- Enum values are immutable pure data. Direct field reads on an enum value are
  errors even when the value's variant declares that field:
  `cannot access '.radius' on enum Shape (match the value to extract its
  fields)` (§5.5). Payload fields are extracted only by `match` (§6.6).
- Place assignment through an enum value is rejected:
  `cannot assign '.radius' on Shape (enum values are immutable; construct a
  new value)`; an intermediate place path (`e.radius[0] = 1`) raises
  `cannot access '.radius' on enum Shape (match the value to extract its
  fields)` (§6.5). To change a field, construct a new enum value.
- Records and enums hold no interior mutability and cannot create reference
  cycles by themselves. When reachable from a shared handle (`cell`, `task`,
  or `channel`), the scoped collector traces record fields and enum payload
  fields like any other container so cycles passing through them are reclaimed
  (§10.4, §10.5); ordinary records and enums add no collector work and no GC
  header bytes.
- Enums are always truthy, are not iterable, indexable, or sliceable, have no
  length, and are not orderable (`cannot iterate over Shape`, `cannot index
  Shape.Circle { radius: 2 } (type Shape)`, `length() of ... (type Shape)`,
  `cannot compare Shape and Shape`). `v.copy()` returns a handle to the same
  immutable value and is the only method enum values accept; any other method
  raises `Shape has no method 'NAME'` (§7.1). Enum type values accept only
  `copy()`; any other method raises `type has no method 'NAME'`.

**Equality, map keys, and display**

- `==` compares enum values structurally: same enum type (same declaration),
  same variant, and field-wise equal values recursively (§4.4). An enum value
  is never equal to a value of another variant or declaration, or to a record,
  map, or list, even with identical fields.
- Enum values are valid map keys when no field is or contains NaN; key
  equality and hashing use declaration identity, variant, and field values
  (§4.8). Enum type values compare by identity like record type values.
- Display and Repr of an enum value are `Name.Variant { field: value, ... }`
  in declaration order with field values in repr form (strings quoted), for
  example `Shape.Circle { radius: 2 }`; a nullary variant renders as
  `Name.Variant` with no braces, for example `Color.Red` (§4.7). Display uses
  the same text; `string(v)` is the display form. `type(v)` returns the
  declared enum name (for example `"Shape"`).

### 4.12 Bytes

`bytes` is a sequence of octets (0–255) with copy-on-write value semantics,
mutable through places like `list`. It is distinct from the immutable Unicode
`string` (§4.9):

```levitas
data = b"\x89PNG\r\n\x1a\n"
print(data[0])                 // 137
print(data[1:4])               // b"PNG"
print(data.hex())              // 89504e470d0a1a0a
print(bytes("héllo").hex())    // 68c3a96c6c6f
print(b"hi".decode())          // hi
print(b"\xff".decode())        // error: invalid UTF-8 at byte 0
```

**Type and value semantics**

- `type(b) == "bytes"`. Bytes values are always truthy. Bytes are a leaf value
  (they contain no nested Levitas values), so they cannot participate in
  reference cycles and add no GC or collector cost (§10.4, §10.5).
- Bytes are COW values like lists: assigning, passing, returning, storing,
  and capturing copy the handle; mutating a bytes value through a place
  (`b[0] = v`, `b.append(x)`, ...) path-copies it first so aliases never
  observe the change (§4.3, §6.5, §7.1).
- Equality is by content (`b1 == b2` iff both are bytes with identical byte
  sequences). Bytes are never equal to strings, lists, or other types.
  Ordering between bytes is lexicographic by byte value 0–255 (§4.5). Bytes
  are valid map keys with content-based equality and hashing (§4.8) and may be
  used with `min`/`max`/`sort` (§7.2).
- Bytes have no Unicode operations and never convert implicitly to or from
  strings or lists.

**Literals and construction**

- `b"..."` and `b'...'` bytes literals (§2.6) produce bytes values.
- The builtin `bytes(x)` constructs a bytes value (§8):
  - `bytes(string)` encodes the string as UTF-8 (always succeeds);
  - `bytes(list)` requires every list element to satisfy the byte rule below,
    producing the corresponding bytes in order (an empty list yields empty
    bytes);
  - `bytes(bytes)` returns a bytes value with the same content;
  - any other argument type raises `cannot convert TYPE to bytes`. Numbers are
    not accepted (there is no zero-filled allocation shorthand).

**Byte values and the byte rule**

- Where a byte value is required — bytes index assignment, `append`/`push`,
  `bytes(list)` elements, and integer operands of `in`/`contains`/`find` — the
  value must be a number satisfying the integer rule (§5.7, label `byte`) and
  lie in `0..=255` inclusive. Errors: `byte must be an integer`,
  `byte must be a number, got TYPE`, or `byte value must be in 0..255`.
  Byte values are never silently truncated or wrapped.

**Indexing, slicing, iteration, and length**

- `length(b)` / `b.length()` is the number of bytes (exact integer).
- `b[i]` returns the byte at integer index `i` as an exact integer in 0–255;
  negative indices count from the end; out of range raises
  `index out of bounds: {i} (length {len})` (§5.4). `b.get(i)` is the same as
  indexing.
- `b[start:stop:step]` returns a **new bytes value** containing the selected
  bytes in order (Python-style bounds and step rules exactly as lists/strings,
  §5.6); slicing copies the selected bytes and never shares mutable storage
  with the receiver.
- `for x in b { ... }` iterates a snapshot handle of the bytes, yielding exact
  integers 0–255 in order (§6.1). `enumerate(b)` returns `[index, byte]` pairs.
- `x in b` (§5.3): an integer `x` satisfying the byte rule tests whether that
  byte value occurs in `b`; a bytes value tests whether it occurs as a
  contiguous subsequence (`b"" in b` is always true). Other left types raise
  `left side of 'in' for bytes must be a byte integer or bytes, got TYPE`.
- `b.contains(x)` and `b.find(x)` accept a byte integer or bytes with the same
  semantics; `find` returns the 0-based byte index of the first occurrence, or
  `-1` if not found (an empty bytes needle is found at index 0).

**Operators**

- `b1 + b2` concatenates two bytes values into a new bytes value.
- `b * n` / `n * b` repeats bytes by an integer count under the repetition
  rules of §5.2 (the repeat-count limit applies).
- Bytes never concatenate or repeat with strings or lists; ordering comparisons
  between bytes and other types raise `cannot compare TYPE and TYPE`, and
  `==` across types is always false.

**Mutation**

- `b[i] = v` and compound forms (`b[i] += v`) are place assignments like list
  index assignment (§6.5): the RHS is evaluated first, index sub-expressions
  follow, the root binding's COW rules apply, and the final byte must satisfy
  the byte rule. `b[i] += 1` reads the byte, applies the numeric operator, and
  stores the result (which must again be in 0..255).
- Mutating methods are `append(x)`/`push(x)`, `extend(other_bytes)`,
  `pop([index])`, `clear()`, and `reverse()` (§7.7). Mutating methods follow
  the same place/COW and read-only-binding rules as lists (§7.1): captured or
  imported bytes bindings reject them as read-only, and mutation of a
  temporary receiver is discarded.
- There is no place descent through a bytes element: `b[0][0] = v` raises
  `cannot mutate through a bytes index (bytes elements are numbers)`.
- Bytes are a single flat buffer; there is no byte-view or shared-slice type.

**Text conversion**

- `bytes(s)` encodes a string to UTF-8 bytes; this is the only string-to-bytes
  conversion and it cannot fail because Levitas strings are sequences of
  Unicode scalar values.
- `b.decode()` strictly validates `b` as UTF-8 and returns a string; a byte
  sequence that is not valid UTF-8 raises a catchable error of kind `"value"`:
  `invalid UTF-8 at byte N`, where `N` is the 0-based byte offset of the first
  invalid byte. No BOM stripping or normalization is performed. No other
  encodings (UTF-16, Latin-1, ...) are supported in core, and `decode()` has no
  lossy mode.

**Display and methods**

- Display and Repr are both `b"..."` with the escaping rules of §4.7
  (printable ASCII literal, `\n`/`\r`/`\t`/`\\`/`\"`, all other bytes as
  lowercase `\xNN`). `string(b)` returns that text; `print(b)` never writes
  raw binary to stdout.
- Read-only methods: `length()`, `get(index)`, `contains(x)`, `find(x)`,
  `hex()`, `decode()`, `to_list()`, and `copy()`; mutating methods:
  `append(x)`/`push(x)`, `extend(bytes)`, `pop([index])`, `clear()`,
  `reverse()` (§7.7). Any other method raises `bytes has no method 'NAME'`.
- `b.to_list()` returns a new list of exact integers 0–255; `b.hex()` returns
  a lowercase hexadecimal string with two characters per byte (`b""` → `""`).

---

## 5. Operators and Expressions

### 5.1 Truthiness operators

| Expression | Semantics |
|---|---|
| `not x` | `Bool(!truthy(x))`; x always evaluated |
| `a and b` | Evaluates `a`. If `a` is falsy, returns `false` **without evaluating `b`**. Otherwise evaluates `b` and returns `Bool(truthy(b))`. |
| `a or b` | Evaluates `a`. If `a` is truthy, returns `true` **without evaluating `b`**. Otherwise evaluates `b` and returns `Bool(truthy(b))`. |

`and`/`or` always yield `bool`, **never the operand value**:
`1 and 2` → `true`; `none or 0` → `true`; `0 or ""` → `true` (short-circuit
because `0` is truthy); `"a" or sideEffect()` → `true` without calling.

### 5.2 Arithmetic and bitwise operators

A `number` is an exact `i64` integer or an IEEE-754 `f64` float under one
`number` type (§4.1). The numeric model is Lua-5.3-like: integers stay exact,
division produces floats, and overflow is an explicit error.

**Numeric arithmetic**

- Base operations `+`, `-`, `*`, `%` on two integer operands, and `**` with a
  non-negative integer exponent, use checked `i64` arithmetic and return an
  exact integer. Overflow raises `integer overflow` (never wrapping and never
  silently promoting to float). Unary `-` on `i64::MIN` raises
  `integer overflow`.
- `/` **always produces a float**, even for two integers (`4 / 2` is float
  `2.0`, which prints as `2`, §4.6). Divisor `0.0` (including `-0.0`) raises
  `division by zero`.
- `%`: integer `%` integer returns integer remainder with the sign of the
  dividend; `i64::MIN % -1` returns integer `0` (not a Rust panic). Float `%`
  follows `f64` remainder. Divisor zero raises `division by zero (in '%')`.
- `**`: integer base with non-negative integer exponent uses checked
  exponentiation (`integer overflow` on overflow). A negative integer exponent
  produces a float `powf` result (`2 ** -1` is `0.5`). If either operand is a
  float, the result is a float via `powf`.
- If either operand of `+`, `-`, `*`, `/`, `%`, or `**` is a float, the other
  is converted to `f64` and the result is float.
- Type-error messages: `cannot add TYPE and TYPE` / `cannot multiply TYPE and
  TYPE` for `+`/`*` on unsupported combinations; `left operand must be a
  number, got TYPE` / `right operand must be a number, got TYPE` for the other
  numeric operators; `operand of '-' must be a number, got TYPE` for unary `-`.

| Op | Operand types | Result / notes |
|---|---|---|
| `-` (binary) | number, number | int/int exact checked, else float |
| `-` (unary) | number | negation; `i64::MIN` → `integer overflow` |
| `+` | number + number | int/int exact checked, else float |
| `+` | string + string | concatenation (new string) |
| `+` | list + list | new list concatenation (shallow handles) |
| `+` | bytes + bytes | concatenation (new bytes) |
| `+` | anything else | `cannot add TYPE and TYPE` |
| `*` | number * number | int/int exact checked, else float |
| `*` | string * number, number * string | repetition by integer count |
| `*` | list * number, number * list | repetition by integer count |
| `*` | bytes * number, number * bytes | repetition by integer count |
| `*` | anything else | `cannot multiply TYPE and TYPE` |
| `/` | number / number | always float division; divisor zero → `division by zero` |
| `%` | number % number | int/int exact checked remainder (`i64::MIN % -1 == 0`), else `f64 %`; divisor zero → `division by zero (in '%')` |
| `**` | number ** number | int ** non-negative int exact checked; negative int exponent or float operand → float `powf` |
| `&`, `\|`, `^` | integer, integer | bitwise and/or/xor on 64-bit two's-complement integers; exact integer result |
| `~` (unary) | integer | bitwise NOT (`~x == -x - 1`); exact integer result |
| `<<`, `>>` | integer, integer | left shift / arithmetic right shift; shift count must be `0 <= n < 64` else `shift count out of range` |

**Bitwise operators** require integer operands (exact integer numbers, or
integral floats accepted by the integer rule in §5.7); non-integers raise
`{operand} must be an integer` and non-numbers raise `bitwise operand must be a
number, got TYPE`.

Repetition rules (`repeat`):

- The count uses the integer rule (§5.7, label `repeat count`): must be an
  integer; otherwise `repeat count must be an integer` /
  `repeat count must be a number, got TYPE`.
- `count <= 0` returns empty string / empty list / empty bytes.
- `count > 1_000_000` is an error: `repeat count is too large`.
- Non-string/list/bytes repeats never reach this (error `cannot multiply ...`).

### 5.3 Membership (`in`)

`x in right`:

- `right` is a **list**: true if any element `== x`.
- `right` is a **map**: true if the map has a key equal to `x` under map
  key equality; a key that is or contains NaN raises
  `cannot use NaN as a map key` (§4.8).
- `right` is a **string**: `x` must be a string (otherwise
  `left side of 'in' for a string must be a string, got TYPE`); returns
  substring test `right.contains(x)`.
- `right` is **bytes**: if `x` is a number it must satisfy the byte rule
  (§4.12: integer 0–255; errors `byte must be an integer`, `byte must be a
  number, got TYPE`, `byte value must be in 0..255`) and tests whether that
  byte value occurs; if `x` is bytes it tests contiguous subsequence (`b"" in
  b` is always true); any other type raises
  `left side of 'in' for bytes must be a byte integer or bytes, got TYPE`.
- Otherwise: `right side of 'in' must be a list, map, string or bytes, got
  TYPE`.

### 5.4 Indexing

`base[key]`:

- **List:** key must be an integer (see §5.7) → index; negative indices count
  from the end (`idx = i + len`). Out of range:
  `index out of bounds: {i} (length {len})` (message shows the original
  possibly-negative `i`).
- **String:** integer index by Unicode scalar; returns one-character string.
- **Bytes:** integer index (see §5.7; negative indices count from the end) →
  byte value as an exact integer 0–255. Out of range:
  `index out of bounds: {i} (length {len})`.
- **Map:** key may be any value except one that is or contains NaN
  (`cannot use NaN as a map key`, §4.8); matching uses exact number and
  structural equality as in §4.4. Missing key: `key not found: REPR`.
- **Other types:** `cannot index REPR (type TYPE)`.

### 5.5 Attribute access (`.name`)

- On a **map**: equivalent to `map["name"]`. Missing key:
  `key not found: "name"`. A map can be accessed with `m.name` only if the key
  is the string `"name"`.
- On a **record**: reads the declared field `name` (§4.10). Reading an
  undeclared field raises `record Point has no field 'name'`. Dot access on a
  record without a call is always a field read.
- On an **enum type value**: `E.Variant` names a variant (§4.11). A nullary
  variant yields that enum value (`Color.Red`); a payload variant read without
  braces raises `variant Shape.Circle has fields; construct it with
  Shape.Circle { ... }`; an unknown variant raises `enum Shape has no variant
  'Circle'`. (Call syntax `E.copy()` is still the any-value method; a variant
  named `copy` is written with braces in a construction literal or in a
  pattern.)
- On an **enum value**: attribute reads are always errors, even when the
  value's current variant has that field:
  `cannot access '.radius' on enum Shape (match the value to extract its fields)`.
- On any **other type**: reading `x.name` is an error even for types with
  methods: `TYPE has no attribute 'name' (methods must be called)`. To invoke a
  method you must call it (`x.name(...)`); extracting it as a value is not
  supported. Host types may opt into property reads (§10.3).
- **Maps stay pure dictionaries:** `m.name(args)` is always a method call, never
  a lookup of a function stored under key `"name"`. Call function-valued map
  entries with `m["name"](args)` (or assign to a variable first). Records
  (§4.10) are the named, fixed-field data abstraction: `p.name` reads a
  declared field, and `p.name(args)` is still a method call, so a function
  stored in a field is called as `(p.name)(args)` or through a variable.

### 5.6 Slicing

`base[start:stop:step]` supports **lists**, **strings**, and **bytes** only;
otherwise `cannot slice REPR (type TYPE)`.

- `start`, `stop`, `step` are evaluated left-to-right when present and must be
  integers under §5.7, with error labels `slice index` / `slice step`
  (`must be an integer` / `must be a number, got TYPE`).
- `step` defaults to `1`; `step == 0` → `slice step cannot be zero`.
- Python-style bounds: explicit negative bounds add `len` (once).
- Positive step: `start` defaults 0 and `stop` defaults `len`; both are
  clamped to `[0, len]`; yields elements at `i = start, start+step, …` while
  `i < stop`.
- Negative step: `start` defaults `len - 1` and `stop` defaults `-1`
  (meaning "before index 0"); both explicit/derived bounds are clamped to
  `[-1, len - 1]`; yields elements while `i > stop`.
  Thus `a[::-1]` reverses, `a[-2::-1]` walks from the second-to-last element
  to the first.
- Result is a new list (elements cloned as handles), new string, or new bytes
  (selected bytes copied).

### 5.7 Integer requirement (`to_i64`)

Operations needing an integer index/repeat count/range bound/slice bound/exit
code accept a `number` under the integer rule:

- an exact integer is accepted over the full `i64` range (subject to any
  smaller limit of the specific operation, such as range/repeat limits or the
  `i32` exit code);
- a float is accepted only if it is finite, integral (`fract() == 0.0`), and
  lies in `[-2^63, 2^63)`; it is converted to the exact integer it represents
  (the same range and rule used for integer/float equality, §4.4). Non-finite,
  fractional, or out-of-range floats fail.

If it is a number but fails: `{what} must be an integer`.
If it is not a number: `{what} must be a number, got TYPE`.
(`what` is e.g. `index`, `insert index`, `repeat count`, `slice index`,
`slice step`, `range() argument`, `exit() argument`, `bitwise operand`,
`byte`.) A byte value (§4.12) additionally requires the resulting integer to
lie in `0..255`; values outside that range raise
`byte value must be in 0..255`.

---

## 6. Statements and Evaluation Semantics

### 6.1 Program and block execution

- Statements execute sequentially. The value of an expression statement is
  evaluated and discarded (except REPL trailing result).
- `if` executes its condition (truthiness), then exactly one branch.
- `while` evaluates its condition before each iteration. Body control flow:
  `break` exits the innermost loop, `continue` starts the next condition
  check, `return` propagates out of the enclosing function (and through the
  loop).
- `for` evaluates the iterable expression once and iterates according to its
  type:
  - **list:** elements of a snapshot of the list, in order;
  - **map:** keys of a snapshot of the map, in insertion order;
  - **string:** one-character strings for each Unicode scalar;
  - **bytes:** exact byte integers 0–255 in order from a snapshot of the
    bytes;
  - **iterator host value (§10.3):** elements consumed lazily, one per
    iteration. No snapshot is taken and nothing is prefetched: each iteration
    performs exactly one native next step on the iterator, and the loop ends
    as soon as that step reports done. Advancing an alias of the same
    iterator inside the loop body consumes elements from the same shared
    position;
  - otherwise: `cannot iterate over TYPE` (`host` for a host value that is
    not an iterator).
  Mutating a source container inside the loop does not change the already
  captured snapshot items. Each iteration binds the loop pattern via
  assignment into the current binding scope, then executes the body. `break`
  exits, `continue` proceeds to the next item, `return` propagates. The loop
  variable remains bound after the loop (or retains its last value) because
  there is no block scope.
- **Iterator lifetime in `for`:** the iterator value is held for the duration
  of the loop and released when the loop exits by any path (completion,
  `break`, `return`, or an error). If the iterable expression produced the
  only handle (for example `for line in std.fs.lines(path) { ... }`), that
  release drops the last handle and the host resource is freed (closed)
  deterministically (§10.4). If another alias still refers to the iterator,
  the resource stays alive until the last handle drops or the host type's
  `close()` is called.
- **Iterator failures in `for`:** if a next step raises a runtime error (for
  example an I/O failure), the error propagates out of the loop like any
  other runtime error: an enclosing `try`/`catch` can catch it, `finally`
  blocks run, and the loop's iterator reference is released as above. A
  raised error is never treated as done and never silently ends the loop.
- **Loop pattern binding** (`bind_pattern`): a variable binds directly; a list
  pattern requires a **list** value of **exact same length**, recursively else:
  - `cannot destructure REPR (type TYPE) as a list`
  - `cannot destructure list of length {n} into {m} names`
  Any other pattern is `invalid destructuring pattern`.

### 6.2 Flow control, errors, and exceptions

**Flow control outside valid contexts**

- `return` outside a function (top-level script): runtime error
  `'return' outside a function` (in file mode with line 0, so displayed without
  `line N:`; in REPL with the statement's line).
- `break` outside a loop: `'break' outside a loop`.
- `continue` outside a loop: `'continue' outside a loop`.
- A `break`/`continue` inside a function body called from within a loop does
  not break the caller's loop: the call returns the flow to `call_value`,
  which reports `'break' outside a loop` / `'continue' outside a loop`.

**Error model**

- Failures are **error values** (§3.2): `type(e) == "error"`, `string(e)` is the
  message, `e.message` and `e.kind` are read-only string properties. Error
  kinds are stable categories (for example `"type"`, `"index"`, `"key"`,
  `"zero_division"`, `"undefined"`, `"arity"`, `"immutable"`, `"io"`, `"host"`,
  `"parse"`, `"value"`, `"user"`, `"task"`, `"channel"`, `"cancelled"`,
  `"process"`); new kinds may be added, but existing kind meanings do not
  change.
- **Catchable:** any runtime error raised while executing a `try` body or
  function called from it — type errors, division by zero, missing key/index,
  undefined variable, use-before-assignment, arity errors, integer overflow,
  immutable/read-only mutation, host errors, and explicit `throw` (§3.2).
- **Not catchable:** lex/parse/load errors (they occur before any module body
  executes), import-resolution and native-module initialization errors (raised
  during module initialization before the importing module's body runs, so no
  user `try` is active), and `exit()` (terminates the process immediately). `return`,
  `break`, and `continue` are control flow, not errors; they propagate through
  `try`/`catch` normally, running intervening `finally` blocks.
- **`try` / `catch` / `finally`:**
  - `catch` catches any error raised in its `try` block; the optional binding
    receives the error value and is local under the function-wide rule
    (§6.4). A `catch` body does not catch its own errors.
  - `finally` runs exactly once on every exit from the `try`/`catch` construct:
    normal completion, caught or uncaught error, `return`, `break`, or
    `continue`. If `finally` itself completes normally, the pending completion
    continues; if it executes `return`/`break`/`continue` or raises an error,
    that completion overrides the pending one.
  - Leaving a frame by error, return, break, or continue unwinds it
    deterministically: local values and host handles held by the frame are
    dropped in reverse scope order (Rust RAII), closing/releasing resources even
    without `finally`.
- **Uncaught errors:** in file mode an uncaught error prints `Error: line N:
  MESSAGE` (or `Error: MESSAGE` when line is 0) to stderr and exits with code 1;
  in the REPL it prints `Error: MESSAGE` to stderr and continues.
- **`throw`:** `throw error_value` re-raises it unchanged; `throw "message"`
  raises a new error with kind `"user"` and that message; throwing any other
  value is a runtime error (`can only throw an error or string`).

### 6.3 Functions and calls

**Parameters and defaults**

- A parameter is `name` (required) or `name = expr` (optional, with a default
  value). Required parameters must precede parameters with defaults; the
  parser reports `required parameter 'NAME' cannot follow parameter 'PREV'
  with a default value`. Parameter names must be unique (`duplicate parameter
  'NAME'` is a parse error). These rules apply to `function` definitions,
  function expressions, and parenthesized arrow lambdas `(a, b = 1) => expr`;
  the single-identifier arrow `x => expr` has no default.
- **Defaults are evaluated at call time, not definition time.** When a call
  omits an optional parameter (and no keyword argument supplies it), its
  default expression is evaluated once for that call, left to right in
  parameter declaration order, in the new call frame after earlier parameters
  are already bound. Supplying an argument (positionally or by keyword) skips
  evaluating that parameter's default. Defaults are never cached or shared
  between calls: `function f(xs = []) { ... }` creates a fresh list for each
  call that omits `xs`. For an `async function`, call-time evaluation of
  defaults is deferred with the body until the returned task starts (§6.7);
  `await` is never allowed in a parameter default expression.
- Default expressions may read earlier parameters (`function f(a, b = a + 1)`),
  the function's own name (bound at frame entry), captured outer bindings,
  module globals/imports, and builtins. Reading a later parameter, or a
  function-wide local assigned only in the body, before it is initialized is
  the ordinary uninitialized-local error
  (`local variable 'NAME' is used before assignment`, §6.4). Default
  expressions are part of the function for scoping: referenced outer locals
  are captured by value at definition time exactly like body references
  (§6.4), and names assigned anywhere in the function body are function-wide
  locals there too.
- A default expression may be any expression (literals, calls, lambdas,
  `match`, `if`, container construction, ...) and may raise errors, which
  propagate from the call site.

**Binding arguments**

- User-defined functions and lambdas (including functions exported from
  modules) accept **positional arguments** followed by optional **keyword
  arguments** matched by parameter name. Built-in functions, built-in
  methods, host-value methods, and native module functions are positional-only:
  passing any keyword argument to them raises
  `NAME() does not accept keyword arguments` (kind `"arity"`), where `NAME` is
  the built-in function or method name; native module functions raise
  `native function MODULE.NAME() does not accept keyword arguments`.
- For a call to a synchronous user-defined function or lambda, a new frame is
  pushed with the function's own name bound to the function value (if named)
  and its `captured` map cloned from the function's captured snapshot.
  Arguments are then bound as follows (argument expressions were already
  evaluated by the caller, under evaluation order below). For an async
  function call, steps 1–3 are performed at the call site to validate and bind
  the returned unstarted task's arguments; no frame executes, and step 4 plus
  the body run only when the task starts (§6.7):
  1. Positional arguments bind parameters in declaration order. If there are
     more positional arguments than parameters:
     `function 'NAME' expects at most N argument(s), got M` (anonymous shown
     as `<function>`; N is the number of declared parameters).
  2. Keyword arguments are processed in source order. A keyword naming no
     parameter raises `function 'NAME' got an unexpected keyword argument 'K'`.
     A keyword targeting a parameter already bound by a positional argument or
     an earlier keyword raises
     `function 'NAME' got multiple values for argument 'K'`.
  3. Any required parameter still unbound raises
     `function 'NAME' missing required argument(s): 'a', 'b'` (names in
     declaration order, each single-quoted and comma-separated).
  4. Remaining unbound optional parameters are initialized left to right by
     evaluating their default expressions in the frame (earlier parameters,
     including earlier defaults, are visible).
  Steps 1–3 complete before any default expression is evaluated or the body
  runs, so a call with too many, unknown, duplicate, or missing required
  arguments never evaluates defaults and never runs the body. Caller-side
  argument expressions are still evaluated before the callee's binding checks,
  as for any call.
- Keyword arguments may be written in any order relative to each other, and
  positional arguments cover the leading parameters only: with
  `function f(a, b = 2, c = 3)`, valid calls include `f(1)`, `f(1, 5)`,
  `f(1, c=9)`, `f(a=1, c=9)`, and `f(c=9, a=1)`; `f(1, b=5, 6)` is a parse
  error (positional after keyword).
- Calling a non-callable value:
  `cannot call value of type TYPE (SHORT)`, where `SHORT` is the value's repr
  truncated to the first 40 characters with `...` appended when longer.
- The body runs as a block. Falling off the end returns `none`.
  `return expr` returns the value; bare `return` returns `none`.
  `return` inside nested blocks/loops returns from the function.
- **Evaluation order for calls:** for non-method calls, the callee expression
  is evaluated first, then all argument expressions (positional arguments and
  keyword argument values) left to right in source order, before argument
  binding begins. For **method calls** (`recv.method(args)`), **arguments are
  evaluated first (left-to-right, including keyword argument values), then the
  receiver** (if it must be evaluated). For `sort`, arguments are evaluated
  first and the receiver after. This ordering is deterministic language
  semantics, mirroring place assignment where the RHS is evaluated before
  target index sub-expressions (§6.5).
- Calls from native code through `HostContext::call(callee, args)` and the
  embedding `call_function(value, args)` pass positional arguments only;
  omitted optional user-function parameters take their defaults normally
  (§10.6). Calling an `async` function through these APIs returns an
  unstarted task value and does not execute its body.
- **Async function calls are lazy.** Calling an async function evaluates the
  callee and argument expressions, performs steps 1–3 of argument binding
  immediately (arity, keyword, duplicate, and missing-required errors are
  raised at the call site), and returns a new unstarted task value; step 4
  (parameter defaults) and the body run only when the task is started.
  See §6.7.

### 6.4 Scoping and closures

There is **no block scope**: `if`, `while`, `for`, `try`/`catch`, `match`
bodies/arms, and nested blocks do not create lexical scopes. Each function
call has one function-level frame holding its local slots and its by-value
captures; top-level code uses the defining module's top-level bindings.

- **Function-wide local bindings.** A name is a **local** of a function if it is:
  - a parameter (including a parameter with a default value);
  - the function's own name (for named functions);
  - any name bound anywhere in the function body by a bare assignment
    (`x = ...`), compound assignment (`x += ...`), destructuring assignment,
    `for` loop pattern, `catch` binding, `match` pattern binding (§6.6), or
    nested `function name(...)` definition (including inside nested
    blocks/loops/try bodies).
  Names bound inside a nested function body belong to the nested function, not
  the enclosing one; the nested function's own name belongs to the enclosing
  function. Local status is determined statically for the whole function,
  independent of runtime order (Python-like). Parameter default expressions
  (§6.3) are part of the function for lookup and locals classification: they
  are evaluated in the function's frame, so a name assigned anywhere in the
  body is a function-wide local when read from a default expression, while
  free names not local to the function follow ordinary capture/global/builtin
  lookup.
- **Uninitialized locals.** A local slot exists from function entry but is
  uninitialized until first assigned; parameters and the function's own name are
  initialized at entry. Reading an uninitialized local raises
  `local variable 'NAME' is used before assignment`. It never falls back to a
  captured variable, module global, or builtin. `lv lint` reports
  definite cases (§12.4).
- **Lookup order (`lookup`):** current call frame's local slot (error if
  uninitialized), then the current frame's `captured` snapshot; then the
  defining module's top-level bindings (own globals and read-only imports,
  §9.6); finally builtins. At top level there is no call frame: lookup checks
  module globals/imports, then builtins. Caller frames are never consulted;
  scoping is lexical.
- **Bare assignment:** inside a function, writes the current function's local
  slot (function-wide rule) and never updates a captured binding or module
  global. At top level, writes the module's own top-level binding; assigning or
  pattern-binding to a read-only imported binding is an error (§9.3).
- **Capture is a by-value snapshot at definition time
  (`snapshot_captured`).** When a function value is created (function definition
  statement, function expression, or arrow desugaring), it captures by value
  the current frame's `captured` entries plus its initialized local values,
  merged with local slots taking precedence: any name that is a local slot of
  the current frame — initialized or not — shadows a same-named captured
  entry, and only initialized local values are added to the snapshot.
  Top-level functions capture no locals; module globals and imports are not
  copied into the snapshot (they are resolved through the defining module
  environment). Caller frames are never captured. Later reassignments in the
  defining scope do not affect a closure's snapshot: the closure sees values as
  of definition time. Snapshot values are handles: containers share
  copy-on-write handles, cells/host values share identity. An outer local that
  is still uninitialized when the closure is created is not captured (and
  suppresses any same-named captured entry from an outer scope); reading that
  name in the closure raises `local variable 'NAME' is used before assignment`.
  Free variables referenced in parameter default expressions (§6.3) are
  captured in the same snapshot as free variables referenced in the body.
- **Captured bindings are read-only.** A closure's captured bindings are a
  read-only snapshot. Place assignment (`x[0] = v`, `x.a = v`) and mutating
  methods of copy-on-write containers (`x.append(1)`, `x.pop()`,
  `m.set(k, v)`, `sort()`, ...) on a captured binding raise `cannot mutate
  captured binding 'NAME' (captured by value; use a cell)`. Read-only methods
  (`length()`, `get()`, `keys()`, `copy()`, string methods, ...) evaluate the
  receiver by value and remain allowed (§7.1). Shared mutable state is explicit
  through `std.cell` and host values: a cell or host value is a shared handle,
  so `c.set(v)` and mutating host-value methods act on the shared interior or
  resource and work even when the binding is captured, imported, or otherwise
  read-only (§7.1, §10.3, §10.5).
- **Module globals.** A name that is neither local nor captured resolves to the
  defining module's top-level binding and is looked up dynamically in that
  module environment. Reading globals is allowed. In-place place mutation of a
  module global container from inside a function (`g.append(1)`,
  `g["k"] = v`) is allowed and persists via copy-on-write; bare assignment to
  `g` in that function would instead make `g` local for the whole function.
- **Imported bindings and module namespaces are read-only.** Bare assignment,
  destructuring, place assignment, and mutating methods of copy-on-write
  containers through an imported binding or namespace are errors (`§9.3`,
  `§9.4`). Read-only methods evaluate the receiver by value and work; `copy()`
  yields a local copy that can be modified locally. Mutating methods of a
  captured/imported `cell` or host handle act through the shared handle and
  remain allowed (§7.1, §10.3, §10.5).
- **Compound assignment (`x += v`).** The target is a bare assignment, so `x`
  is local to the function by the function-wide rule. It reads the current local
  slot (must be initialized), applies the binary/bitwise operator, and stores
  the result back into the same local slot. At top level it updates the module
  binding; imported bindings reject it as read-only.
- **Recursion.** Named function values bind their own name in the call frame, so
  nested functions can recurse without self-referential cycles. Top-level
  functions recurse and are mutually recursive through dynamic module-global
  lookup (globals are not captured).
- **Builtins.** Builtin names are resolved last in `lookup`. They can be
  shadowed by locals/parameters/captured variables/imports/globals and are
  first-class values (e.g. `p = print; p(1)`). Builtin names alone are not
  mutable places.
- **Static-resolution note.** Function-wide locals, captures, and read-only
  flags are statically determined across the body and parameter default
  expressions; the bytecode VM resolves locals to frame slots and captures
  only the free variables actually referenced (§13.4).

### 6.5 Assignment and mutation places

An assignment target is either a destructuring list pattern or a **place**.

**Destructuring assignment** (`[a, [b, c]] = expr`):

- Only plain `=` is allowed on list-literal targets (compound operators are
  parse errors `invalid assignment target`).
- The RHS is evaluated first, then `bind_pattern` assigns names recursively
  into the current function's local slots (function-wide local rule, §6.4) or,
  at top level, module globals; read-only imported bindings reject the
  assignment. Errors as in §6.1. Match pattern bindings (§6.6) follow the same
  assignment rules.

**Place assignment** (`x = v`, `x[i] = v`, `x.a.b[k] = v`, and compound
forms):

1. Evaluate the RHS expression **first** (`new_value`).
2. If the target is a simple variable:
   - `=`: store `new_value` via `assign_var`.
   - compound: look up old value, apply binary operator, store result via
     `assign_var`.
3. Otherwise, decompose the target into a root variable name plus path segments
   of `Index(expr)` / `Key(name)` from the outermost `Var` down. If the chain is
   not rooted at a variable, error `invalid assignment target`.
   All index sub-expressions along the path are evaluated **left-to-right**
   (`place_parts`) after the RHS. (For compound assignment, the old place value
   is then read before mutation.)
4. For compound assignment, read the old value through the place, apply the
   binary operator with `new_value` (via the same arithmetic rules as §5.2).
5. Resolve the root binding:
   - **local slot** (function-wide local, §6.4): must be initialized (else
     `local variable 'ROOT' is used before assignment`); mutable place allowed;
   - else **captured binding**: rejected as read-only
     (`cannot mutate captured binding 'ROOT' (captured by value; use a cell)`);
   - else **defining-module global**: mutable place allowed; mutation persists
     in the module environment via copy-on-write;
   - else **imported binding or module namespace**: rejected as read-only
     (§9.3, §9.4);
   - else `undefined variable 'ROOT'`.
   A `cell` root is never a mutable place as a binding: `c.set(v)` mutates the
   cell interior through its handle and does not require a mutable place
   (§10.5).
6. Descend intermediate segments with `descend_mut`, path-copying each
   container with `Rc::make_mut`:
   - **Index into list:** resolves integer index (negative allowed); index must
     be in bounds (otherwise `index out of bounds`); descends into that element.
   - **Index into map:** key must already exist and must not be or contain NaN
     (`cannot use NaN as a map key`, §4.8); missing: `key not found: REPR`.
     Descends into the value.
   - **Key on map** (`.name` intermediate): key string `"name"` must already
     exist; missing: `key not found: "name"`. Descends into the value.
   - **Key on record** (`.name` intermediate): field `name` must exist on the
     record's type; missing: `record Point has no field 'name'`. Path-copies
     the record and descends into the field value.
   - **Key on enum** (`.name` intermediate): rejected as immutable:
     `cannot access '.name' on enum NAME (match the value to extract its fields)`.
   - **Index into string:** `cannot mutate through a string index (strings are
     immutable)`.
   - **Index into bytes:** `cannot mutate through a bytes index (bytes elements
     are numbers)`.
   - **Key on other type:** `cannot access '.name' on TYPE`.
   - **Index on other type:** `cannot index REPR (type TYPE)`.
7. Write the final segment with `set_final`:
   - **Index on list:** integer index (negative allowed), must be in bounds
     (otherwise `index out of bounds: {i} (length {len})`), replaces element.
   - **Index on map:** validate the key is not or does not contain NaN
     (`cannot use NaN as a map key`); `map_insert` replaces the value if an
     equal key exists (keeping position, with integer and equal whole-number
     float keys identified, §4.8), otherwise **inserts a new key at the end**.
   - **Key on map:** inserts/replaces key string as above.
   - **Key on record:** field `name` must exist on the record's type; missing:
     `record Point has no field 'name'`. Replaces the field value. Unknown
     fields are always errors and are never inserted.
   - **Key on enum:** rejected as immutable:
     `cannot assign '.name' on NAME (enum values are immutable; construct a new value)`.
   - **Index on bytes:** integer index (negative allowed), must be in bounds
     (otherwise `index out of bounds: {i} (length {len})`); the value must
     satisfy the byte rule (§4.12: `byte must be an integer`, `byte must be a
     number, got TYPE`, `byte value must be in 0..255`); replaces the byte.
   - **Index on string:** `strings are immutable: cannot assign to a string index`.
   - **Key on other type:** `cannot assign '.name' on TYPE`.
   - **Index on other type:** `cannot assign index on REPR (type TYPE)`.

Notes:

- Place assignment creates a container mutation only along the path; if the
  root value is shared with another variable, the root is copied first
  (copy-on-write), so the other variable is unaffected. Paths may pass through
  record fields (`p.pos.x = 1`, `p.items.append(x)`), which path-copy each
  shared record like any other container. Paths cannot pass through or assign
  into enum values (enum values are immutable, §4.11). Bytes may be mutated at
  a final index (`b[0] = 65`) but cannot be traversed as an intermediate place
  target (§4.12).
- Place assignment to a local or module-global container is allowed and
  persistent (module global mutations persist in the defining module). Place
  assignment rooted at a captured binding, imported binding, or module
  namespace is rejected as read-only (see step 5).
- A root that is only a builtin name (not bound) is not mutable: assignment to
  an unbound builtin place reports `undefined variable 'NAME'`.
- Assignment itself has no value and cannot be used inside expressions.

### 6.6 Pattern matching (`match`)

`match` is an expression (§3.3). It evaluates its scrutinee once, then tests
its arms top to bottom and evaluates the body of the first arm whose pattern
matches and whose optional guard is truthy:

```levitas
enum Expr {
    Num { value },
    Add { left, right },
    Neg { operand },
}

function eval(e) {
    return match e {
        Expr.Num { value } => value
        Expr.Add { left, right } => eval(left) + eval(right)
        Expr.Neg { operand } => -eval(operand)
    }
}
```

**Evaluation**

- The scrutinee is evaluated once, first.
- **Pattern heads are resolved before any arm is tested**, left to right over
  the arms. For a variant pattern, the path before the final name is evaluated
  with ordinary lookup rules (locals, captured bindings, module globals and
  imports; an undefined name raises `undefined variable 'NAME'`) and must
  yield an enum type value; otherwise `variant pattern requires an enum type
  value, got REPR (type TYPE)`. The final name must be a variant of that enum;
  otherwise `enum Name has no variant 'V'`. Every field named in the pattern
  must belong to that variant; otherwise `variant Name.V has no field 'f'`.
  Head resolution errors are raised even if an earlier arm would have matched.
  (Pattern heads have no side effects: they only read variables, namespaces,
  and type values.)
- Arms are then tested in source order. An arm is selected when its pattern
  matches and its guard (if present) evaluates truthy under the usual
  truthiness rules (§4.2). Only the selected arm's body executes.
- A block arm body (`{ ... }`) executes its statements and evaluates to `none`
  — blocks never produce values in Levitas. An expression arm body yields its
  expression's value, which is the value of the `match`. `return`, `break`,
  and `continue` inside a block arm act on the enclosing function or loop.
- **No match:** if no arm matches (or every matching arm's guard is falsy), the
  `match` raises a catchable runtime error of kind `"value"`: `no match for
  value REPR` (for example `no match for value Shape.Circle { radius: -1 }`).
  It never silently falls through or evaluates to `none` (contrast Python).

**Patterns**

- `_` — wildcard: matches any value and binds nothing. A bare `_` is a
  wildcard only in patterns; elsewhere it remains an ordinary identifier.
  `_name` is an ordinary variable binding.
- `name` — variable binding: matches any value and assigns it to the binding
  under the same rules as destructuring assignment (§6.5): inside a function to
  the function-wide local slot (§6.4); at top level to the module's top-level
  binding; assigning to a read-only imported binding raises `cannot assign to
  imported binding 'name'` when the pattern binds. A binding pattern is
  irrefutable: it matches every value.
- **Literal patterns:** `none`, `true`, `false`, number literals (including a
  leading `-`, e.g. `-1`, `-2.5`), string literals, and bytes literals
  (`b"..."`). A literal pattern matches only a value of the same type that is
  equal to the literal under `==` (§4.4) — so `1` matches `1.0` (exact
  integer/float equality), `-0.0` matches `0`, `true` never matches `1`, and
  `b"a"` matches only bytes equal to `b"a"` (never `"a"` or `[97]`). Literal
  patterns are constants only: no expressions, variables, or dotted constants
  (use a guard for those).
- **Variant patterns:** `Type.Variant { field: pattern, ... }` matches only an
  enum value whose enum type is the resolved declaration and whose variant is
  `Variant`, with each listed field matching its subpattern. Nullary variants
  are written `Type.Variant`. Braces are optional: `Shape.Circle` or
  `Shape.Circle {}` tests the variant without constraining any field, and
  `Shape.Circle { radius }` constrains only the listed fields (unlisted fields
  are ignored). Fields may be listed in any order and at most once; a
  duplicate is a parse error (`duplicate field 'f' in pattern`). Shorthand
  `{ radius }` is equivalent to `{ radius: radius }` (binds a local named
  `radius`); `{ radius: r }` binds `r`; `{ radius: _ }` ignores the field;
  subpatterns nest arbitrarily, e.g. `Expr.Add { left: Expr.Num { value: 0 },
  right }`.
- **Guards:** `pattern if expr => body`. The guard is evaluated after the
  pattern matches, with the pattern's bindings assigned, and selects the arm
  only when the guard's value is truthy (only `false` and `none` are falsy).
  A failed guard falls through to the next arm. A guarded arm never counts as
  covering its patterns for exhaustiveness.
- **Bindings and scope:** every name bound by any arm pattern is an ordinary
  function-wide local of the enclosing function (§6.4), or a module top-level
  binding at top level — there is no per-arm block scope. Duplicate bindings
  within one pattern are a parse error (`duplicate binding 'x' in pattern`);
  the same name bound in different arms refers to the same local slot.
  Bindings are assigned when their pattern matches, before the guard and body
  run, and may be reassigned like any local. Because bindings are function-wide
  locals, a value bound in an arm remains in its slot after the `match`: if a
  later arm is selected, names bound only by earlier tested arms keep the
  values from those tests (including an arm whose guard failed); names no arm
  assigned keep their previous value or stay uninitialized.
- Patterns never mutate or consume the scrutinee; matching reads a handle to
  the value. Containers match by value semantics (no partial moves, no
  references).

**Static diagnostics**

- At runtime, `match` accepts a scrutinee of any type and never requires
  patterns to be exhaustive; dynamic values are governed by the catchable
  no-match error above.
- `lv lint` performs best-effort static analysis (§12.4): when the
  scrutinee's possible shapes are statically known (for example a freshly
  constructed enum variant, a comparison result, or a literal), it reports
  **warnings** for arms that leave some variant or value unhandled (listing
  the missing cases), for unreachable arms (for example arms after an
  unguarded binding or `_`, or arms naming a variant a known scrutinee cannot
  have),
  and **definite errors** for matches that are statically certain to fail.
  Warnings do not change the exit code; the runtime error remains the actual
  guarantee for values whose shape is not statically known.

### 6.7 Async functions, tasks, and structured concurrency

**Async functions and lazy calls**

- An async function is declared with `async function` (statement, named or
  anonymous expression) or an `async` arrow lambda (`async x => expr`,
  `async () => expr`, `async (a, b = 1) => expr`). It is an ordinary function
  value (`type(f) == "function"`) with the same scoping, capture, parameter,
  and display rules as a synchronous function, except that its body is
  evaluated as a resumable task.
- Calling an async function **does not execute its body immediately**. The
  call evaluates the callee and argument expressions in the ordinary order
  (§6.3), performs argument binding checks 1–3 (arity, keyword names,
  duplicates, missing required parameters), and returns a new **unstarted
  `task` value** bound to the callable and arguments. An argument-binding
  error is raised immediately at the call site. Parameter default expressions
  and the body execute only when the task starts.
- `await` is permitted in the body of an async function (including nested
  blocks, loops, `try`/`catch`/`finally`, and expressions) and in top-level
  code of a script, module, or REPL input. It is a parse error inside a
  synchronous function or lambda (including one nested inside an async
  function or top-level code) and in any parameter default expression.
- `await expr` evaluates `expr` once. The value must be a `task`
  (`await expects a task, got TYPE`, kind `"type"`). If the task is already
  completed, `await` returns its cached result or re-raises its cached error
  immediately without suspending and without acting as a cancellation point.
  Otherwise `await` suspends the current task until the target completes (see
  ownership, cancellation, and scheduling below) and resumes with the result or
  error.
- A task is **one-shot**: it starts at most once and caches its completed
  outcome (value or error). Multiple tasks may await the same task handle;
  all receive the same result or error. Awaiting the currently running task
  from itself raises `task cannot await itself` (kind `"task"`) instead of
  deadlocking. Completed task results/errors are retained only as long as a
  task handle is reachable (completed children are not retained by their
  owner's scope record; §6.7 scope closing below).
- Calling a synchronous function from an async function, or an async function
  from a synchronous function, is allowed; the latter simply returns the task
  value.

**Task values and structure**

- `type(t) == "task"`; tasks are truthy, display/repr as `<task>`, compare
  by handle identity, and `copy()` returns the same task handle (§4.1, §4.4,
  §4.7). Task state is shared across aliases. Task handles are local to their
  isolate and are not transferable across isolate or channel boundaries
  (§10.7).
- A task has state **unstarted**, **running** (including suspended), or
  **completed** (with a value or an error value). It is either started by
  `await` (if unstarted) or explicitly started with `std.task.spawn(task)`.
  Every task also has a sticky **pending cancellation request** state
  (initially false) and a **shielded** state (initially false; true for tasks
  created by `std.task.shield`; §6.7 Cancellation).
- `std.task.spawn(task)` is a synchronous bundled function (§10.7):
  - its argument must be a task; otherwise
    `std.task.spawn() argument must be a task, got TYPE` (kind `"type"`);
  - it requires an unstarted task; spawning a running task raises
    `task has already started`, and spawning a completed task raises
    `task has already completed` (kind `"task"`);
  - it attaches the task as a child of the currently executing task, appends
    it to the current isolate's ready queue, and returns the same task handle.
    The current task continues running; spawning does not suspend it. If the
    current task has a pending cancellation request, the newly attached child
    records the pending request too and, unless it is shielded, completes
    with the cancellation error when started without running defaults or body.
- `std.task.scope(callable, args...) -> task` and
  `std.task.shield(callable, args...) -> task` are synchronous bundled
  functions that create explicit nested structured-scope tasks:
  - `callable` must be a function value (user function, closure, builtin, or
    native function); otherwise they raise
    `std.task.scope() first argument must be callable, got TYPE` or
    `std.task.shield() first argument must be callable, got TYPE` (kind
    `"type"`). Extra arguments are passed positionally (keyword parameters of
    `callable` are not accepted; wrap the call in a closure to fix keywords).
  - Both return a new unstarted task bound to `callable` and `args`. When
    the task starts, it invokes `callable(args...)` as its body. If the
    invocation returns a `task` value (an async callable, or a synchronous
    wrapper that returns a task), the invoking task awaits and adopts that
    task as its result (starting it as an owned child if unstarted);
    otherwise the invocation value is the task's result. The task runs as a
    fresh structured scope and drains its own owned children before reporting
    completion.
  - `std.task.scope` has no special cancellation behavior. `std.task.shield`
    creates a task that is shielded for its entire lifetime, and its owned
    descendants inherit that shielded state (§6.7 Cancellation).
  - Async functions and async lambdas also act as structured scopes: their
    execution is a task with the same implicit ownership scope. Use a helper
    async function/async lambda or `std.task.scope` for an explicit nested
    scope inside a long-lived task; use `std.task.shield` for cancellation-
    masked cleanup.
- Every isolate has a **root task** that executes module initialization and
  the entry module (or REPL input). Every task has at most one owner (the task
  that spawned it, or the task whose `await` started an unstarted task) and an
  ordered list of live owned children in the order they were attached. A task
  cannot outlive its owner's completion.

**Structured scope closing and unobserved errors**

When a task's body finishes, any pending `finally` blocks have run as part of
normal unwinding. Scope closing then runs before the task reports completion:

- **Owner bookkeeping:** an owner tracks only its live owned children plus the
  unobserved non-cancellation error outcomes (kind and message, in attachment
  order) needed for scope close. Successful child results that were never
  awaited are released when the child completes; completed child frames,
  results, and error bookkeeping are released as soon as the child completes
  and is no longer needed, even while the owner stays alive. A child's cached
  outcome remains available through any task handle that is still reachable.
- **Observation:** an owned child's non-cancellation error becomes observed
  for scope propagation when the **owner's own `await`** of that child
  delivers it (whether caught or not). An `await` by any other task receives
  the same cached result/error for that waiter but does not clear the owner's
  unobserved-error obligation. Multiple awaiters see the same cached error;
  once the owner has observed it, it does not fail the owner at scope close.
- **Normal completion (value):** at scope close the task waits for all live
  owned children to complete under these rules:
  - if an unobserved non-cancellation child error already exists, the task
    requests cancellation of all live owned children (and their descendants)
    immediately, waits for them to finish, and completes with the first such
    error in child-ownership order; errors or cancellation outcomes produced
    during this teardown do not replace it;
  - otherwise the task waits for live children normally; if a child completes
    with an unobserved non-cancellation error while the task is closing, the
    task requests cancellation of the remaining live children, waits for them,
    and completes with the earliest unobserved non-cancellation error in
    child-ownership order (teardown errors do not replace it);
  - if a live child itself completes with a cancellation outcome without being
    awaited, that cancellation does not fail the owner; successful child
    results that were never awaited are discarded. If no unobserved
    non-cancellation error remains, the task completes with its own value.
- **Abnormal completion (uncaught error or cancellation):** the task requests
  cancellation of all live owned children (and their descendants), waits for
  every child to finish, and then completes with its original error. Errors or
  cancellation outcomes produced by children during this teardown do not
  replace the original completion.
- **Cancellation during scope waiting:** if cancellation is requested while a
  normally-completing task is waiting for children, it switches to the
  abnormal path: it cancels and waits for children and completes with the
  cancellation error.
- The root task's uncaught error is reported by the runner as an ordinary
  uncaught runtime error. When the root task completes, its scope has drained:
  no task owned by the isolate remains running.
- Because every task body is itself a scope, a long-lived owner (for example a
  REPL or server loop) bounds child lifetimes and unobserved-error bookkeeping
  by running each unit of work through a nested async function/lambda,
  `std.task.scope`, or awaiting the child handles it starts.

**Cancellation**

Cancellation is **cooperative, persistent (sticky), and delivered as a
catchable error value** of kind `"cancelled"` with message
`task cancelled`. A task that has a pending cancellation request remains
pending until it completes; delivering or catching the error does not clear
the request.

- `std.task.cancel(task)` is a synchronous bundled function (§10.7):
  - its argument must be a task (`std.task.cancel() argument must be a task,
    got TYPE`, kind `"type"`);
  - if the task is unstarted and not shielded, it transitions directly to
    completed with the cancellation error and never runs its defaults or body
    (an unstarted shielded task records the masked request and runs normally
    when started, per **Shielding** below);
  - if the task is running or suspended, it records a sticky pending
    cancellation request on that task and all owned descendants (recursively);
    requesting cancellation of a task that already has a pending request is an
    idempotent no-op, and a call on an already completed task (or a shielded
    task that completed normally) is an idempotent no-op returning `none`;
  - the request propagates to descendants and is inherited by any child
    attached while the owner's request remains pending (§6.7 Task values); a
    child attached to a pending-cancellation owner is marked pending at
    attachment and, unless shielded, completes cancelled when started without
    running its defaults or body.
- **Cancellation points and delivery:** while a task has a pending request, is
  not shielded, and executes script code:
  - a task is never preempted arbitrarily by the scheduler; cancellation is
    delivered at its next **cancellation point**, which is any operation that
    would suspend the task, an async channel operation (send/receive) before
    it commits or registers a waiter, an async host operation before it starts
    or while it is pending, `std.task.yield_now`, or a **synchronous VM
    cancellation safepoint** (loop back-edge or function call boundary);
  - awaiting an unstarted or running incomplete task delivers the cancellation
    error before attaching/starting the target or waiting (the target is not
    started or awaited), unless that target is shielded (see shield rule
    below);
  - awaiting an already-completed task is not a cancellation point;
  - a task already suspended at an `await`, async channel operation, or
    async host operation whose pending request is unmasked has its pending
    operation cancelled without consuming a channel message or corrupting a
    task result, and resumes to raise the cancellation error at that
    await/operation;
  - the synchronous VM cancellation safepoint exists so that a CPU-bound
    script loop can observe cancellation promptly even without an `await`;
    it is cancellation delivery only, never scheduling preemption, automatic
    yielding, or reordering of the ready queue;
  - after a cancellation error is caught, the request remains pending and each
    subsequent unmasked cancellation point raises a fresh cancellation error.
    A task whose body reaches normal completion after catching cancellation
    without encountering another unmasked cancellation point completes
    normally (cooperative cancellation loses the race), and code that wants
    to continue after cancellation must leave the task/shield scope rather
    than rely on swallowing the error;
  - `try`/`catch`/`finally` work normally: caught cancellation is an error
    value; `finally` runs on cancellation; errors in `finally` override the
    pending cancellation as usual, and `return`/`break`/`continue` inside
    `finally` override pending cancellation too. Async cleanup inside
    `finally` or a `catch` handler uses `await std.task.shield(cleanup)`.
- **Shielding:** a shield task and its owned descendants have a sticky
  shielded state for their lifetime. Pending cancellation requests are still
  recorded and propagated to a shielded task/descendant, but delivery is
  masked: its cancellation points do not raise the cancellation error, its
  pending channel/host operations are not cancelled by the request, and
  `HostContext::check_cancelled()` returns `Ok(())` while shielded. A
  shielded task finishes its work (and drains its scope) and reports its
  normal result or ordinary error; pending cancellation is discarded when it
  completes.
  - Awaiting a shielded task is not an interrupting cancellation point for
    the waiter: if the waiter has a pending cancellation request, it still
    starts/awaits the shielded task and resumes normally with its result or
    error; the waiter's own pending cancellation applies again at its next
    cancellation point after that await. `std.task.spawn` of a shielded task
    attaches it normally; cancellation requests on the owner are recorded on
    the shielded child but not delivered.
- A synchronous native call is never interrupted mid-call: cancellation is
  observed after the call returns at the next VM safepoint/cancellation point,
  unless the native function calls `HostContext::check_cancelled()`
  (§10.6) and returns the resulting error. Long-running synchronous native
  calls therefore delay cancellation and block the whole isolate; waiting
  operations are provided as async host operations (§10.6).
- A task suspended on an unmasked async host operation whose cancellation is
  delivered cancels the operation: the runtime invokes the operation's
  cancellation hook, drops the operation, and resumes the task with the
  cancellation error once cancellation cleanup has acknowledged; host
  operations must be cancel-safe and release resources deterministically
  (§10.6). A request that arrives while the task is shielded does not cancel
  the in-flight operation while the shield remains active.
- A native call that never returns, or an infinite loop inside a shielded
  task, can delay its own cancellation and its owner's completion
  indefinitely; structured concurrency guarantees ordering and ownership, not
  forcible preemption. Script loops that are not shielded are interrupted at
  VM cancellation safepoints.

**Scheduling, yielding, and determinism**

- Each isolate has one cooperative, single-threaded executor. It never runs
  two tasks in the isolate at the same time and never preempts a running task
  at an arbitrary instruction to schedule another task. A task runs until it
  completes, suspends at an `await`/async host operation/channel wait, calls
  an operation that yields, or receives an unmasked cancellation error at a
  cancellation point/VM safepoint.
- The ready queue is **FIFO**. Starting a task (spawn or starting an unstarted
  task by `await`), waking a task after an awaited task completes, completing
  a channel operation that readies a waiter, and a host completion delivery
  each append the task to the tail of the ready queue. A task is enqueued at
  most once; stale or duplicate wakes are ignored.
- When several awaiters wait for the same task, they are awakened in the order
  they began waiting. When several senders/receivers wait on a channel, they
  are serviced in FIFO waiting order, with cancelled waiters removed without
  consuming or reordering messages (§10.7).
- `await` of a completed task does not suspend. `await` of an unstarted task
  attaches it as a child, starts it at the tail of the ready queue, and
  suspends the current task; when the target completes, the waiter resumes at
  the tail after other ready tasks. If the current task has a pending
  unmasked cancellation request and the target is not shielded, `await` raises
  the cancellation error before attaching or starting the target.
  `std.task.yield_now()` is an async bundled operation that completes with
  `none`; `await std.task.yield_now()` moves the current task to the tail
  and lets already-ready tasks run first, unless the caller has a pending
  unmasked cancellation request, in which case it raises the cancellation
  error instead (a shielded caller yields and completes with `none`).
- There is no time slicing and no automatic yield in loops. A synchronous loop
  that never awaits or yields monopolizes its isolate's executor until it
  finishes or observes cancellation at a VM safepoint; use
  `await std.task.yield_now()` to cooperate or move CPU-bound work to another
  isolate. Determinism is guaranteed for a single isolate given the same
  external completion order: synchronous execution, ready-queue order, task
  ownership, and channel waiter order are specified, while completion order of
  external host operations is observed in delivery order and cross-isolate
  execution is inherently concurrent.
- Module top-level and entry top-level code execute in the isolate's root task;
  top-level `await` is allowed and suspends the root task while other ready
  tasks in that isolate may run. Module initialization remains dependency-first
  and sequential (§9.5); top-level code never detaches a task from the root
  scope.

---

## 7. Methods

Method call syntax is `receiver.method(args...)` (a Call whose callee AST node
is `Get`). There is no way to partially apply or retrieve a bound method as a
value.

### 7.1 Dispatch and mutation semantics

Method call syntax is `receiver.method(args...)`. Arguments are evaluated
first, left-to-right, then the receiver is handled according to whether the
method is **read-only** or **mutating**.

**Read-only methods** evaluate their receiver by value and never require a
mutable place. They work on locals, module globals, captured bindings,
imported bindings, module namespaces, and temporary values alike.

- any value: `copy()`
- record: only `copy()` (no other methods, §4.10)
- record type: only `copy()` (no other methods)
- enum value: only `copy()` (no other methods, no direct field access, §4.11)
- enum type value: only `copy()` (no other methods)
- task: only `copy()` (no other methods; use `std.task` and `await`, §6.7)
- list: `length()`, `index()`, `count()`, `get()`
- bytes: `length()`, `get()`, `contains()`, `find()`, `hex()`, `decode()`,
  `to_list()`, `copy()`
- map: `length()`, `keys()`, `values()`, `items()`, `get()`, `contains()`,
  `has()`
- string: every string method (strings are immutable)
- cell: `get()` (and `copy()`); host values: methods the host type marks
  read-only (§10.3)
- channel: `send(value)` and `receive()` are **async methods** (calling them
  returns a task value; the operation runs when the task is awaited or
  spawned, §10.7); they act through the shared channel handle and never
  require a mutable place

**Mutating methods** either change a copy-on-write container binding in place
or act through a shared handle:

- list: `append()`, `push()`, `extend()`, `pop()`, `insert()`, `remove()`,
  `clear()`, `sort()`
- bytes: `append()`, `push()`, `extend()`, `pop()`, `clear()`, `reverse()`
- map: `pop()`, `remove()`, `set()`, `clear()`
- cell: `set()` — **shared-handle exception:** a cell is a shared handle, so
  `set()` mutates the cell's interior through the handle, not the variable
  binding. It never requires a mutable place and works on captured, imported,
  or otherwise read-only bindings and on temporaries (§10.5).
- channel: `close()` — **shared-handle exception:** closes the channel through
  the shared handle, never requires a mutable place, and is idempotent; works
  on captured, imported, or otherwise read-only bindings and temporaries
  (§10.7).
- host values: methods the host type marks mutating (§10.3) —
  **shared-handle exception:** like a cell, a host value is a shared handle, so
  a mutating host method mutates the underlying resource through the handle,
  never requires a mutable place, and works on captured, imported, or
  otherwise read-only bindings and on temporaries (§10.3, §10.6).

For a mutating method of a copy-on-write container (list, map, or bytes) whose
receiver is a place rooted at a variable (`Var`, `Index`, or `Get` rooted at
`Var`), the root binding is resolved:

- **local slot** (initialized) or **module global**: allowed. Each container
  level on the path is path-copied via `Rc::make_mut`, so the mutation affects
  that binding's path only and persists (in the local slot, or in the defining
  module's global) while preserving copy-on-write isolation from aliases.
- **captured binding**: rejected with `cannot mutate captured binding 'NAME'
  (captured by value; use a cell)`.
- **imported binding or module namespace**: rejected as read-only (§9.3,
  §9.4); read-only methods remain available by value. Shared-handle mutation
  through a cell or host value is handled above and remains allowed.
- **unbound builtin-only name**: `undefined variable 'NAME'` (e.g.
  `print.append(1)` unless `print` was assigned first).

If a copy-on-write container mutating method's receiver is not a place (a
literal, call result, parenthesized expression, etc.), it is evaluated to an
owned temporary and the method is applied to that temporary; any mutation is
discarded. The method's return value is still returned (useful for `pop()`,
`join()`, `copy()`, etc.).

Additional rules:

- `copy()` is accepted with **0 arguments on any value** (checked before
  type-specific dispatch). For ordinary values it returns a handle clone
  (copy-on-write snapshot); for cells, tasks, channels, and host values it
  returns the same shared handle; for module namespaces it returns the same
  namespace.
- Methods are positional-only: a keyword argument in a method call
  (`recv.method(x=1)`) raises `METHOD() does not accept keyword arguments`
  (kind `"arity"`), where `METHOD` is the method name. This applies to every
  built-in and host-value method.
- Calling a method on a value of type `none`, `bool`, `number`, `error`, or
  `function` (other than `copy`) yields `TYPE has no method 'NAME'`. A record
  value accepts only `copy()`; any other method yields `Point has no method
  'NAME'` using the declared record name. An enum value accepts only `copy()`;
  any other method yields `Shape has no method 'NAME'` using the declared enum
  name. A record type value or enum type value accepts only `copy()`; any
  other method yields `type has no method 'NAME'`.
- Unknown methods on a container type yield `list has no method 'NAME'`,
  `map has no method 'NAME'`, `string has no method 'NAME'`, or
  `bytes has no method 'NAME'`; tasks and channels yield
  `task has no method 'NAME'` and `channel has no method 'NAME'`.
- Every method checks arity; mismatches give
  `NAME() expects ARITY argument(s), got N`, where ARITY lists allowed counts
  joined by `" or "` (e.g. `pop() expects 0 or 1 argument(s), got 2`).
- Map methods that take a key reject keys that are or contain NaN with
  `cannot use NaN as a map key` (§4.8).

### 7.2 `sort()` (lists)

`list.sort()` / `list.sort(key_function)`:

- Arity 0 or 1 (`sort() expects 0 or 1 argument(s), got N`).
- The receiver (after evaluating arguments) must evaluate to a **list**, else
  `sort() must be called on a list, got TYPE`.
- A snapshot of the receiver's items is taken, then keys are computed:
  - no argument: keys are the items themselves;
  - with argument: keys are produced by calling the key value with each item
    as its single argument, in item order. Any call error propagates.
- Non-empty keys must be **all numbers, all strings, or all bytes**; otherwise
  `sort() keys must be all numbers, all strings, or all bytes` (empty lists
  sort trivially).
- Sorting is **stable ascending** using `compare_values`; ties preserve
  original relative order. Any NaN number key raises `cannot compare NaN`
  during key validation. Because keys are pre-validated, comparison cannot fail
  during sorting (numbers use `partial_cmp`, strings lexicographic by scalar
  order, bytes lexicographic by byte value).
- `sort()` is a mutating method (§7.1). The sorted result is written back
  into the receiver if the receiver is a mutable place rooted at a local slot
  or module global; captured bindings, imported bindings, and namespaces reject
  it as read-only. If the receiver is a temporary (literal, call result, etc.),
  the sorted temporary is discarded.
- Always returns `none`.

### 7.3 List methods

Read-only methods: `length`, `index`, `count`, `get`, `copy`. Mutating
methods: `append`/`push`, `extend`, `pop`, `insert`, `remove`, `clear`,
`sort` (§7.1).

| Method | Arity | Returns | Semantics / errors |
|---|---|---|---|
| `length()` | 0 | number | Number of elements. |
| `append(x)` / `push(x)` | 1 | none | Appends `x` at the end. |
| `extend(list)` | 1 | none | Appends all elements of the argument; argument must be a list else `extend() expects a list, got TYPE`. |
| `pop([index])` | 0 or 1 | element | Removes and returns last element by default, or element at integer index (negative allowed, bounds error). Empty list: `pop from empty list` (checked before index validation when no index). |
| `insert(index, value)` | 2 | none | Inserts `value` before `index`. `index` must be integer (`to_i64`, label `insert index`). Negative index adds length, clamped to minimum 0; non-negative is clamped to at most length. Never out-of-bounds. |
| `remove(value)` | 1 | none | Removes the first element equal (`==`) to `value`; if none: `remove: value not in list: REPR`. |
| `clear()` | 0 | none | Removes all elements. |
| `index(value)` | 1 | number | Zero-based index of first equal element; if absent: `index: value not in list: REPR`. |
| `count(value)` | 1 | number | Number of elements equal (`==`) to `value`. |
| `get(index)` | 1 | element | Same as indexing: integer index, negative allowed, bounds error. |
| `sort([key])` | 0 or 1 | none | See §7.2. |
| `copy()` | 0 | list | Handle clone (any-value method; read-only, works on captured/imported receivers). |

### 7.4 Map methods

Read-only methods: `length`, `keys`, `values`, `items`, `get`,
`contains`/`has`, `copy`. Mutating methods: `pop`/`remove`, `set`, `clear`
(§7.1). All methods taking a key reject keys that are or contain NaN (§4.8).

| Method | Arity | Returns | Semantics / errors |
|---|---|---|---|
| `length()` | 0 | number | Number of key-value pairs. |
| `keys()` | 0 | list | Keys in insertion order. |
| `values()` | 0 | list | Values in insertion order. |
| `items()` | 0 | list | List of `[key, value]` 2-element lists in insertion order. |
| `get(key[, default])` | 1 or 2 | value | Value for key under map key equality (`==` with exact integer/float keys, §4.4), or `default` if provided, else `none`. Does not error on missing; NaN-containing keys raise `cannot use NaN as a map key`. |
| `pop(key[, default])` / `remove(key[, default])` | 1 or 2 | value | If key exists: removes the pair and returns its value (order of remaining keys preserved). If missing: returns `default` if provided; otherwise error `key not found: REPR`. |
| `set(key, value)` | 2 | none | Inserts key with value; existing equal key has its value replaced in place (keeps position); new key appended at end. |
| `contains(key)` / `has(key)` | 1 | bool | Whether the key exists (map key equality §4.4; NaN-containing keys raise `cannot use NaN as a map key`). |
| `clear()` | 0 | none | Removes all pairs. |
| `copy()` | 0 | map | Handle clone (any-value method; read-only, works on captured/imported receivers). |

(Note: map has `has` as an alias of `contains`; list has no `has`.)

### 7.5 String methods

Strings are immutable; all string methods return new values and never mutate
the receiver.

| Method | Arity | Returns | Semantics / errors |
|---|---|---|---|
| `upper()` | 0 | string | Unicode uppercase mapping. |
| `lower()` | 0 | string | Unicode lowercase mapping. |
| `strip()` / `trim()` | 0 | string | Trim Unicode whitespace both ends. |
| `lstrip()` | 0 | string | Trim leading whitespace. |
| `rstrip()` | 0 | string | Trim trailing whitespace. |
| `length()` | 0 | number | Number of Unicode scalar values (`chars().count()`). |
| `split()` | 0 | list | Split on runs of whitespace (`split_whitespace`), omitting empty parts and trimming ends. Result list of strings. |
| `split(sep)` | 1 | list | `sep` must be a string (`split() separator must be a string, got TYPE`) and non-empty (`split() separator must not be empty`). Splits on separator with Rust `str::split`, preserving empty fields (leading/trailing/consecutive separators yield `""` parts). |
| `join(list)` | 1 | string | Joins elements of `list` using the receiver string as separator. Argument must be a list (`join() expects a list, got TYPE`). String elements are inserted raw; non-string elements are formatted with Display (`format!("{}", v)`). |
| `replace(from, to)` | 2 | string | Replaces all occurrences of `from` with `to`. Both must be strings (`replace() first argument must be a string, got TYPE` / `replace() second argument must be a string, got TYPE`). Empty `from` follows Rust `str::replace` behavior. |
| `contains(s)` | 1 | bool | Substring test; argument must be string (`contains() argument must be a string, got TYPE`). |
| `starts_with(s)` | 1 | bool | Prefix test; arg must be string (`starts_with() argument must be a string, got TYPE`). |
| `ends_with(s)` | 1 | bool | Suffix test; arg must be string (`ends_with() argument must be a string, got TYPE`). |
| `find(s)` | 1 | number | Character index of the first occurrence of string `s`, or `-1` if not found. Arg must be string (`find() argument must be a string, got TYPE`). |
| `copy()` | 0 | string | Handle clone (any-value method; read-only). |

### 7.6 Any-value method

| Method | Arity | Semantics |
|---|---|---|
| `copy()` | 0 | Returns a clone of the receiver handle. For ordinary COW values (including records, lists, and bytes) this is a shared snapshot (later mutation copies on write); enum values are immutable, so copying returns a handle to the same value. Works on all value types, including lists, maps, strings, bytes, numbers, none, bool, functions, builtins, errors, records, record type values, enum values, enum type values, cells, host values, and namespaces. For cells, host values, and immutable record/enum type values it returns the same shared handle (so `c == c.copy()` for cells, `Point == Point.copy()`, `Shape == Shape.copy()`); for namespaces the same namespace. Read-only: works on captured/imported receivers. |

### 7.7 Bytes methods

Read-only methods: `length`, `get`, `contains`, `find`, `hex`, `decode`,
`to_list`, `copy`. Mutating methods: `append`/`push`, `extend`, `pop`,
`clear`, `reverse` (§7.1). Byte-value arguments follow the byte rule of §4.12
(integer 0–255: `byte must be an integer`, `byte must be a number, got TYPE`,
`byte value must be in 0..255`). Mutating methods follow the same place/COW
and read-only-binding rules as list methods (§7.1); mutating a temporary
receiver is discarded.

| Method | Arity | Returns | Semantics / errors |
|---|---|---|---|
| `length()` | 0 | number | Number of bytes. |
| `get(index)` | 1 | number | Byte value as an exact integer 0–255; same as indexing: integer index, negative allowed, bounds error. |
| `contains(x)` | 1 | bool | `x` is a byte integer (tests whether that byte occurs) or bytes (tests contiguous subsequence); other types: `contains() argument must be a byte integer or bytes, got TYPE`. |
| `find(x)` | 1 | number | 0-based byte index of the first occurrence of byte integer or bytes `x`, or `-1` if absent (an empty bytes needle returns 0). Other types: `find() argument must be a byte integer or bytes, got TYPE`. |
| `hex()` | 0 | string | Lowercase hexadecimal string, two characters per byte; `b""` → `""`. |
| `decode()` | 0 | string | Strict UTF-8 decode; invalid input raises kind `"value"` `invalid UTF-8 at byte N` (0-based offset, §4.12). |
| `to_list()` | 0 | list | New list of exact integers 0–255 in byte order. |
| `append(x)` / `push(x)` | 1 | none | Appends one byte (byte rule). Mutating method. |
| `extend(bytes)` | 1 | none | Appends all bytes of the argument; argument must be bytes else `extend() expects bytes, got TYPE`. Mutating method. |
| `pop([index])` | 0 or 1 | number | Removes and returns last byte by default, or byte at integer index (negative allowed, bounds error). Empty bytes: `pop from empty bytes` (checked before index validation when no index). Mutating method. |
| `clear()` | 0 | none | Removes all bytes. Mutating method. |
| `reverse()` | 0 | none | Reverses bytes in place. Mutating method. |
| `copy()` | 0 | bytes | Handle clone (any-value method; read-only, works on captured/imported receivers). |

---

## 8. Builtin Functions

Builtin names (resolved when no local/captured/global shadows them):

```
print  length  type  string  bytes   integer  float  boolean  enumerate
range  input   args  now   abs     min      max      exit
```

Builtin values are first-class: they can be stored in variables, passed as
arguments, compared (by name), and printed (`<builtin name>`).

| Builtin | Arity | Returns | Semantics / errors |
|---|---|---|---|
| `print(...)` | any (0+) | none | Formats each argument with Display, joins with a single space, prints a newline to stdout. |
| `length(x)` | 1 | number | String char count, bytes byte count, list length, or map pair count. Other types: `length() of REPR (type TYPE)`. |
| `type(x)` | 1 | string | Type name: `none`, `bool`, `number`, `string`, `bytes`, `list`, `map`, `function` (for both user functions and builtins), `error`, `cell`, `host`, or `module`; for a record value the declared record name (for example `"Point"`, §4.10); for an enum value the declared enum name (for example `"Shape"`, §4.11); for a record type value or enum type value `"type"`. |
| `string(x)` | 1 | string | Display formatting of `x` (strings unchanged; containers rendered in repr form; bytes rendered as `b"..."`). |
| `bytes(x)` | 1 | bytes | Binary conversion (§4.12): string → UTF-8 encoded bytes (never fails); list → bytes whose elements satisfy the byte rule (`byte must be an integer`, `byte must be a number, got TYPE`, `byte value must be in 0..255`); bytes → bytes with the same content. Other types: `cannot convert TYPE to bytes`. |
| `boolean(x)` | 1 | bool | Truthiness of `x` (only `false`/`none` false). |
| `integer(x)` | 1 | number | Convert to an exact integer `number` (`i64` subtype): integer → itself; float → finite value truncated toward zero, error `cannot convert number to integer` if non-finite or outside `i64` range; bool → 0/1; string → trimmed text parsed as an exact integer if it is a plain decimal integer fitting `i64`, otherwise parsed as `f64` and truncated toward zero (must be finite and in range); parse failure `invalid integer: "TEXT"`. Other types: `cannot convert TYPE to integer`. |
| `float(x)` | 1 | number | Convert to a float `number` (`f64` subtype): number → same value rounded to `f64` if integer (or itself if float); bool → 0.0/1.0; string → trimmed text parsed directly as `f64` (failure `invalid float: "TEXT"`; Rust's float parser accepts forms like `1e3`, `inf`, `NaN`). Other types: `cannot convert TYPE to float`. |
| `abs(x)` | 1 | number | Absolute value preserving numeric kind: exact integer (checked; `abs(i64::MIN)` raises `integer overflow`) or float. Non-number: `abs() argument must be a number, got TYPE`. |
| `min(a, ...)` / `max(a, ...)` | 1+ | value | Returns the smallest/largest argument (original value, not converted) using `compare_values` ordering (numbers with exact mixed integer/float ordering, strings lexicographic, bytes lexicographic by byte value; NaN/incomparable error). Zero args: `min() expects at least 1 argument, got 0` / `max() expects at least 1 argument, got 0`. Ties keep the earlier argument. |
| `enumerate(x)` | 1 | list | Returns list of `[index, value]` pairs (0-based exact integers). `x` may be a list (elements), string (chars), bytes (byte integers 0–255), or map (keys in insertion order); otherwise `enumerate() expects a list, string, map or bytes, got TYPE`. |
| `range(stop)` / `range(start, stop)` / `range(start, stop, step)` | 1–3 | list | All arguments must be integers under §5.7 (label `range() argument`). Defaults: start 0, step 1. `step == 0` → `range() step must not be zero`. Computes the sequence length with checked/overflow-safe arithmetic; if empty returns `[]`. If the count exceeds `10_000_000` → `range() is too large`. Produces half-open arithmetic sequence of exact integers `[start, start+step, ...]` while `step > 0 ? i < stop : i > stop`. |
| `input([prompt])` | 0 or 1 | string | If prompt given, prints it via Display without newline and flushes stdout. Reads one line from stdin; strips trailing `\n` and `\r` characters (`trim_end_matches(['\n','\r'])`). EOF yields `""`. Read error: `input() failed: OS_ERROR`. |
| `now()` | 0 | number | Monotonic milliseconds (f64) from a process-local epoch initialized once on the first `now()` call in the process. Not a wall-clock timestamp and not guaranteed to be `0` for any particular caller (a library may call `now()` first); use differences of `now()` values for elapsed time. |
| `args()` | 0 | list | List of script arguments (strings) passed after the source file path on the command line. Empty in REPL or when none passed. |
| `exit([code])` | 0 or 1 | (never returns) | Immediately terminates the process with the given exit code (integer via `to_i64`, label `exit() argument`, converted to `i32`; default 0). `exit()` is not catchable by `try`/`catch`. |

Builtin arity errors use `NAME() expects ARITY argument(s), got N` (for
`min`/`max` special-cased as above). `length()`, `enumerate()`, and
`range()` produce exact integer numbers; `length`, list/map/bytes indices, and
bytes byte values are exact integers up to the `i64` range (implementation
resource limits may cap allocation sizes, but no `2^53` limit applies to exact
integers).

Built-in functions are **positional-only**: any keyword argument in a call
raises `NAME() does not accept keyword arguments` (kind `"arity"`), where
`NAME` is the built-in name, checked before the built-in's own arity check.
The same applies to built-in methods (§7.1) and native module functions
(§10.6, `native function MODULE.NAME() does not accept keyword arguments`).

---

## 9. Modules and Imports

This section specifies the module and import system. The 0.1.0 reference
interpreter implements it; the design below is normative.

`import`, `from`, and `as` are **reserved keywords** (§2.3).

### 9.1 Syntax

```ebnf
import_decl    := 'import' dotted_name ( 'as' IDENT )? ;
from_decl      := 'from' dotted_name 'import' import_item ( ',' import_item )* ','? ;
import_item    := IDENT ( 'as' IDENT )? ;
dotted_name    := IDENT ( '.' IDENT )* ;
```

Forms:

| Form | Binds in the importing module |
|---|---|
| `import a.b.c` | `c` → read-only namespace of module `a.b.c` |
| `import a.b.c as x` | `x` → read-only namespace of module `a.b.c` |
| `from a.b.c import foo` | `foo` → exported value of `foo` in module `a.b.c` |
| `from a.b.c import foo as bar, baz` | `bar` and `baz` → exported values |

Rules:

- Import declarations are allowed **only at the top level** of a program or
  module (as direct statements of the module's top-level block). They are not
  allowed inside functions, `if`/`while`/`for` bodies, expressions, or nested
  blocks.
- Import declarations are **static and hoisted**: the entire file is scanned
  before any module body executes, and all imported bindings are installed and
  visible throughout the importing module regardless of where the declaration
  appears textually.
- One module per `import` declaration: `import a, b` is **not** supported (use
  two declarations). One or more items are allowed in a `from ... import`
  declaration; an optional trailing comma is allowed in the item list.
- **No** wildcard import (`from x import *`), parenthesized item lists,
  relative dot imports (`.foo`, `..foo`), dynamic import expressions
  (`import(expr)`), default exports, re-export syntax (`export ...`), or
  package-resolution features.
- Malformed declarations or declarations in a non-top-level position are parse
  errors (with the usual `file: line:col: message` reporting).

### 9.2 Module Resolution and Identity

- **Project root:** imports are always resolved relative to the project root —
  never relative to the importing file and never to the current working
  directory (unless that is the root).
  - A directory containing `levitas.toml` is a project manifest/root marker.
    When the entry file contains at least one top-level `import`/`from`
    declaration, the runtime searches upward from the entry file's directory
    (including that directory) for the nearest ancestor containing
    `levitas.toml`; if found, that directory is the project root. This search
    is **lazy**: a single-file program with no imports performs no
    `levitas.toml` filesystem probes, keeping cold start free of extra stat
    calls (§13.3).
  - If no manifest is found, `lv <file.lv>` / `lv run` uses the
    directory containing the entry file as the project root.
  - Tool commands (`test`, `lint`, `fmt`) use the nearest ancestor
    manifest from the current working directory; without a manifest the
    project root is the current working directory (§12.1).
  - `--root <dir>` (or the embedder's project-root setting) overrides the
    project root for any command. For the REPL the project root is the process's
    current working directory at startup unless overridden.
  - `levitas.toml` currently only needs to exist to mark the root; optional
    tooling configuration keys in it are specified by the tooling sections
    (§12).
- **Name → file mapping:** a dotted module name `a.b.c` maps to exactly one
  source path:

  ```
  <project-root>/a/b/c.lv
  ```

  Each dotted segment is an identifier; the `.lv` extension is implicit and
  fixed. Source modules have no search path, no `LEVITAS_PATH`/environment
  lookup, no extension alternatives, no package `__init__`/index file
  convention, and no filesystem probing beyond the exact mapped path.
- **Native modules:** the top-level segment `std` is reserved for bundled
  native modules supplied by the runtime (§10.2), and an embedder may register
  additional native modules by explicit registration. These resolve against
  the runtime's native module registry rather than the filesystem, before file
  mapping or dynamic-plugin probing is attempted; see §10.2 for naming and
  collision rules.
- **Dynamic plugins:** when dynamic native plugin loading is enabled by policy
  (§10.8), a non-`std` module name consisting of a single identifier that has
  no source file mapping is resolved against the enabled plugin search
  directories in order. The official CLI's only search directory is
  `<project-root>/src/`. Plugin probing never applies to dotted names and
  never shadows a mapped `.lv` source file or registered native module.
- **Identity:** a file module's identity is its canonical file path. The same
  file imported via multiple paths/aliases is the **same module**, initialized
  once. The entry file itself is the root module and participates in identity
  resolution: an import that resolves to the entry file's path is a circular
  import. Native modules (§10.2) are identified by their registered module
  name instead of a path; dynamically loaded native modules (§10.8) are
  likewise identified by module name.
- **Display name:** the module's dotted name relative to the project root
  (e.g. `utils.math`); the entry file displays by its file stem (e.g. `main`).
- Missing or unreadable module files are **load-time errors**, reported before
  any code runs (§11.5).

Example layout:

```levitas
// main.lv
import utils.math
from utils.text import slugify, wrap as wrap_text

print(utils.math.add(1, 2))       // utils.math namespace
print(slugify("Hello World"))     // direct from-import binding
print(wrap_text("hi", 20))
```

```levitas
// utils/math.lv
function add(a, b) { return a + b }

function _internal() { return 42 }   // private: not exported
```

```levitas
// utils/text.lv
import utils.math                     // root-relative, like main.lv

function slugify(s) { return s.lower().replace(" ", "-") }

function wrap(s, width) {
    return if s.length() > width { s } else { s }
}
```

### 9.3 Visibility and Exports

- **Enforced underscore privacy:** a top-level binding whose name begins with
  `_` is private to its module. Private names cannot be imported with
  `from ... import` and do not appear in the module namespace.
- **Exports** of a module are a frozen snapshot taken when the module finishes
  initialization, containing every **own** (non-imported) top-level binding
  whose name does not start with `_`. This includes top-level function
  definitions and top-level variable bindings created during module
  initialization (assignments, destructuring, `for` loop variables at module
  top level, `record` and `enum` declarations, `match` pattern bindings at top
  level, etc.). Builtins are never exported.
- **Imported names are not re-exported.** If module `a` does
  `from b import foo`, then `foo` is private to `a` and is not part of `a`'s
  exports; another module must import `foo` from `b` directly. This is the
  Rust-like rule (importing does not re-export).
- **Imported bindings are strictly read-only.** In the importing module's
  top-level scope, assigning to, redefining, or pattern-binding an imported
  name is an error (load-time error when syntactically detectable, otherwise
  runtime `cannot assign to imported binding 'NAME'`). Place assignment and
  mutating methods of copy-on-write containers (lists, maps, bytes) through an
  imported binding are also rejected (`cannot mutate imported binding 'NAME'
  (read-only)`): e.g. `from utils.data import items; items.append(1)` and
  `items[0] = v` are errors. Shared-handle mutation is the explicit exception:
  `c.set(v)` on an imported `cell` and mutating host-value methods on an
  imported host handle act through the handle and remain allowed (§10.3,
  §10.5). Read-only methods (`items.length()`, `items.copy()`, `items.get(0)`,
  string methods, ...) evaluate the receiver by value and remain allowed (§7.1).
  `copy()` produces a local value that may be modified locally. Inside a
  function, a bare assignment to an imported name is a bare assignment and is
  therefore local to the whole function under §6.4, shadowing the import within
  that function; it never rebinds the import and starts uninitialized until
  assigned.
- **No in-place mutation of copy-on-write values through imports or
  namespaces** (see also §9.4). Export snapshots and imported handles are
  frozen views for ordinary COW values; the exporter and other importers are
  never affected by container mutation through an importer. Shared-handle
  state (`cell`/host value interiors) is the deliberate exception: handles
  copied into snapshots keep their identity, so interior/resource mutation
  through one alias is visible through every alias (§10.4, §10.5).
- **Snapshot bindings, no live bindings:** `from` imports copy the exported
  value handle at initialization time; `import` namespaces reference the
  frozen export table. If a module's own functions later mutate a module-level
  container in place, copy-on-write means the frozen namespace snapshot and
  other importers keep the COW value as of module completion; internal module
  state and imported namespaces do not stay live-linked. Cells, tasks,
  channels, and host values embedded in an export are shared handles; their
  interior/state/resource state remains visible through all aliases (§10.4,
  §10.5).

### 9.4 Namespace Value

A module namespace is a read-only first-class value:

- **Type:** a distinct value type reported by `type(ns)` as `"module"`.
- **Display / repr:** `<module DOTTED_NAME>` (e.g. `<module utils.math>`).
- **Equality:** two namespace values are equal (`==`) iff they refer to the
  same module identity (same canonical module). A namespace is never equal to
  a value of another type. `copy()` is accepted (any-value method) and returns
  the same namespace handle (so `ns == ns.copy()` is true).
- **Attribute read:** `ns.name` returns the exported value bound to `name`.
  Missing export → `module 'a.b' has no exported name 'name'`; a private
  `_name` → `name '_name' in module 'a.b' is private`. Reading an exported
  record type value is an ordinary read-only attribute read, so
  `ns.Point { x: 1 }` constructs a record (§4.10). Reading an exported enum
  type value likewise yields the enum type value: `ns.Shape.Circle { radius: 1 }`
  constructs a variant and `ns.Color.Red` reads a nullary variant (§4.11).
- **Attribute call:** `ns.name(args...)` **calls the exported function value**
  with no receiver/`self` binding — a module namespace is not a method
  receiver. If the export is not callable, the normal non-callable error
  applies. Reading `ns.name` without calling yields the function value
  (functions remain first-class). `from`-imported functions are called as
  ordinary variable callees. Keyword arguments follow §6.3: an exported
  user-defined function accepts them according to its parameters, while
  built-in and native exports are positional-only.
- **No mutation of the namespace or COW exports:** assigning or
  compound-assigning an attribute (`ns.name = v`, `ns.name += v`) raises
  `module 'a.b' is read-only: cannot assign '.name'`. Place-chained mutation
  of copy-on-write containers through a namespace is also rejected as
  read-only: `ns.items[0] = v`, `ns.items.append(1)`, `ns.items.set(...)`,
  `ns.items.sort()` raise `module 'a.b' is read-only: cannot mutate '.name'`.
  Shared-handle interior/resource mutation is the explicit exception: calling
  `ns.c.set(v)` on an exported `cell` or a mutating method on an exported host
  handle works through the handle without rebinding or mutating the namespace
  (§7.1, §10.3, §10.5). Read-only access remains allowed: `ns.items[0]`,
  `ns.items.length()`, `ns.items.copy()`, and calling exported functions
  `ns.fn()`. Indexing, slicing, iteration, membership, and container methods
  on the namespace value itself are not supported (ordinary type errors for
  `module`: `cannot index <module a.b> (type module)`, `cannot iterate over
  module`, `module has no method 'name'`). Only `copy()` is accepted on the
  namespace itself.
- Namespaces can be stored in variables, passed as arguments, returned, and
  placed in containers like any other value.

### 9.5 Static Loading, Validation, and Initialization

Loading is a separate **static phase** that completes before any module body
executes. The order is:

1. **Parse entry:** lex/parse the entry file and collect its top-level import
   declarations.
2. **Resolve graph:** for every imported name, resolve it in the order of
   §9.2/§10.8: the runtime's native module registry, the project-root source
   mapping, then (for an enabled dynamic plugin name with no source file) the
   plugin search directories. Source modules are read as UTF-8, lexed, and
   parsed; each canonical file is parsed once. Dynamically loaded plugins are
   opened and their ABI version, module descriptor, and export metadata are
   validated. Recursively collect each module's imports. Any missing module,
   read error, plugin load/ABI/validation error, or lex/parse error aborts
   loading before any user code runs. Errors identify the offending
   file/module. Manifest discovery for the project root happens here, only for
   files that have import/from declarations (§9.2).
3. **Static validation:** check for:
   - circular imports (§ below);
   - duplicate imported binding names within a module
     (`duplicate import binding 'x'`);
   - imported binding names colliding with the module's own syntactically
     visible top-level declarations
     (`cannot bind import name 'x': already defined in this module`). Because
     Levitas has no block scope, this scan walks top-level `if`, `while`,
     `for`, `match`, and `try`/`catch` bodies/arms recursively (they create
     module bindings; `catch e` binds `e`, match arm patterns bind names) and
     stops at `function` bodies.

   (Checking that a `from` import names an existing exported binding happens
   in step 4, immediately after the dependency's exports are frozen and before
   the importing module's body runs — see below.)
4. **Topological initialization:** execute module bodies once each in
   deterministic dependency-first order. For each module, visit its import
   declarations in source order (depth-first); initialize each not-yet-initialized
   dependency recursively, then execute the module's own top-level statements
   in order. Native modules — bundled, embedder-registered, or dynamically
   loaded (§10.2, §10.8) — initialize once per interpreter through their init
   hook (if any) when first reached, before the importing module's body runs.
   All of the module's imports are bound before its body starts.
   Already-initialized dependencies are skipped. After a dependency's exports
   are frozen, every `from ... import` binding from that dependency is
   resolved: a missing or private name aborts execution with the error from
   §11.5 before the importing module's body runs (the dependency itself has
   already initialized and may have run top-level statements). The entry module
   executes last.
5. **Freeze exports:** after a module's body completes, freeze its export
   snapshot (§9.3) and mark the module initialized.

- **Imported modules may contain arbitrary top-level statements** (in addition
  to function/variable definitions). Those statements run exactly once, in the
  deterministic dependency-first order above. They cannot contain import
  declarations inside nested blocks/functions; all import declarations are
  top-level and are processed during the static phase. (A future stricter mode
  could restrict library modules to declarations only, but the baseline design
  allows top-level statements.)
- **Top-level `await`:** module top-level code executes in the isolate's root
  task (§6.7), so `await` is allowed at module top level. It suspends the root
  task while already-ready tasks in the isolate may run; it never causes
  another module's body to initialize early. Module initialization remains
  sequential in dependency-first order, and an uncaught error from a top-level
  await aborts initialization/execution like any other runtime error in the
  module body.
- **Circular imports are rejected.** If resolution encounters a module that is
  currently being loaded (an in-progress ancestor in the DFS), loading fails
  with `circular import: a -> b -> a` showing the cycle using module display
  names. There is no partial initialization and no circular-import support.
- **Failure ordering:** graph construction and static validation (missing
  files, read/lex/parse errors, bad import placement, duplicate/conflicting
  import bindings, cycles) all complete before step 4, so those errors never
  leave half-initialized modules behind. Missing/private `from`-import names are
  detected in step 4 after the dependency's exports are frozen and before the
  importer body runs; already-initialized modules are not rolled back on that
  error.

### 9.6 Module Environments and Scoping

- Every module (including the entry module) has its **own environment**: its
  own top-level bindings plus its read-only imported bindings and frozen
  exports. The entry module's globals are never visible to imported modules.
- **Lookup** for code executing in a module follows the existing frame rules
  plus module isolation:

  1. the current call frame's local slots (function-wide locals; error if
     uninitialized), then its `captured` snapshot (by-value, unchanged from
     §6.4); caller frames are never consulted;
  2. the **defining module's** top-level bindings (own globals and read-only
     imported bindings of the module where the currently executing function was
     defined);
  3. the builtin names (§8), resolved last.

  Code never sees the importer's or caller's module globals; cross-module
  access happens only through explicit imports.
- **Assignment:**
  - inside a function call, bare/compound/destructuring assignment, loop
    patterns, catch bindings, match pattern bindings (§6.6), and nested
    function definitions bind function-wide locals (§6.4); they never write a
    module global or import;
  - at module top level, bare assignment writes the module's own top-level
    binding table; attempting to assign/rebind an imported binding is an error
    as described in §9.3;
  - place assignment and mutating methods of copy-on-write containers resolve
    the root against the current call frame first: a local slot (initialized)
    or the defining module's own global is mutable (path-copied per §6.5);
    captured bindings, imported bindings, and namespaces are read-only and
    rejected for these mutations. Place mutation never crosses into another
    module's environment. Shared-handle mutation (`cell.set()`, mutating
    host-value methods) acts through the handle and remains allowed wherever
    the handle is reachable (§7.1, §10.3, §10.5).
- **Function values carry their defining module identity.** When a function is
  defined in module `m`, its value records `m` (a module-environment
  identifier/arena index, not a borrowed reference into the caller). Calling
  it from any other module still resolves globals and captures relative to
  `m`. This allows module functions to recurse, call other functions in their
  module, and use module-level bindings and imports regardless of who calls
  them — while preserving the acyclic `Rc` value graph: module environments
  are owned by the interpreter's module arena, and function values refer to
  them by identifier, avoiding `Rc` cycles for mutually recursive functions
  and closures.
- **Builtins** are resolved last in every module; each module may shadow them
  independently through its own bindings/imports.
- **Capture semantics are unchanged:** function definitions/expressions take a
  by-value snapshot of the current frame's captures and initialized locals at
  definition time (§6.4). Module top-level bindings are not copied into that
  snapshot; they are resolved dynamically through the defining module's
  environment.

### 9.7 REPL Behavior

- The REPL runs inside one persistent root module whose project root is the
  process working directory at startup.
- Top-level `import`/`from` declarations entered in the REPL use the same
  static resolution, validation, and initialization rules; a loaded module is
  cached for the REPL session and initialized at most once.
- Modules are not hot-reloaded: editing an imported file on disk and importing
  it again reuses the already-initialized module. (Restart the REPL to reload.)
- Import bindings created in the REPL root are read-only like any other
  module's imported bindings; REPL globals/functions persist as root-module
  top-level bindings across inputs.
- Multi-line input joining (`... ` prompt / `is_eof`) is unchanged; an import
  declaration is a complete statement once its dotted/import list is complete.
- **Async input:** each REPL input executes as the isolate root task (§6.7), so
  top-level `await` is allowed. Before the next prompt, the root task's scope
  has closed and drained: every task started by the input has completed or was
  cancelled, so tasks never leak across inputs. The root module and its
  globals persist as before.

### 9.8 Interaction with Existing Semantics

- The value types, truthiness, equality, ordering, operators, slicing, and
  methods of §§4–7 apply unchanged except for the new `module` value described
  in §9.4.
- `print(ns)` prints `<module NAME>`; `string(ns)` produces the same Display
  text; `type(ns)` returns `"module"`; `ns == ns2` follows identity rule;
  `boolean(ns)` is true (only `none`/`false` are falsy); namespaces are valid
  map keys/container elements (compared by identity).
- `length(ns)` is an error (`length() of <module ...> (type module)`).
- The `copy()` method works on namespaces; no other methods do.
- When a program contains no import declarations, the entry file is simply the
  only module and no manifest discovery or module machinery runs. The specified
  core semantics (newline-aware parsing, function-wide locals, non-associative
  comparisons, NaN-key rejection, integer model, error handling) still apply to
  single-file programs.

---

## 10. Standard Library and Native Modules

This section specifies the Rust-backed standard library, native modules, host
values, cells, the concurrency runtime and modules, and the embedding API. The
0.1.0 reference interpreter implements the host-value, native-module, and
embedding APIs (§§10.3, 10.4, 10.6), the bundled `std.cell`, `std.math`,
`std.json`, `std.task`, `std.channel`, `std.isolate`, `std.time`, `std.fs`,
`std.env`, and `std.process` modules (§10.5), and the concurrency runtime
including its async host-operation ABI (§10.7). `std.test` and the remaining
planned modules at the end of §10.5 are specified design not yet implemented
(§14.4).

### 10.1 Principles

- **Batteries included, no install step.** Core functionality ships in the
  single `lv` binary. Scripts do not need a package manager for the
  standard library.
- **Native is an implementation detail.** Scripts import native and
  Levitas-written modules through the same `import` syntax and consume them
  through the same namespace values (§9.4).
- **Rust-backed, narrowly exposed.** Native functionality is written in Rust
  and exposed through a small host interface rather than ad-hoc hidden
  builtins.
- **Lazy.** Unused standard-library, native, and dynamic-plugin modules cost no
  startup time or memory; plugin directories are not probed without an import
  (§10.8, §13.3).
- **Capability-scoped.** Scripts can reach only the host functionality that the
  runtime or embedder actually registers or explicitly enables (for example
  dynamic plugin search directories, §10.8).

### 10.2 Native modules and resolution

- Bundled native modules live under the reserved top-level module segment
  `std`, for example `import std.fs` or `from std.json import parse`. The `std`
  segment resolves against the runtime's native module registry and never
  against a file or directory named `std`.
- Embedders may register additional native modules on an interpreter instance
  by dotted module name. Registration fails if the name is `std`, begins with
  `std.`, or collides with an already registered native module. The native
  registry is checked before filesystem mapping, so a registered native module
  takes precedence over a project file of the same name; embedders should
  namespace host modules (for example `myapp.fs`) to avoid shadowing project
  files. Host-registered modules never resolve by filesystem probing.
- Native modules participate in the static loading model of §9: resolved and
  validated as part of the module graph, initialized once, exported through a
  frozen namespace, with `_` privacy and read-only imports. They are not live
  bindings; shared state is carried by host values and `std.cell` handles.
- Native modules are declared in Rust through the native-module definitions
  of §10.6. Bundled and embedder-registered modules are compiled into the
  interpreter binary or embedding application; external plugins are loaded on
  demand from shared libraries through the versioned ABI of §10.8. Both forms
  expose the same native-module contract.
- Dynamically loaded native plugins are not registered ahead of time. When
  dynamic loading is enabled by policy (§10.8), a non-`std` single-identifier
  module name with no project source file resolves to a plugin library in the
  enabled search directories. The native registry and project source files
  always take precedence, and plugin files are never probed by filesystem
  scanning at startup.
- Only modules actually imported by the program are initialized, and only
  imported plugin libraries are loaded.

### 10.3 Host values (opaque handles)

A distinct value category represents Rust-owned resources and objects that are
not plain Levitas data: file handles, sockets, regex objects, iterators,
database connections, or embedder-defined objects. Its type name is
`"host"` as specified:

- `type(x) == "host"`; host values are truthy.
- **Equality:** identity by default (`Rc::ptr_eq`); immutable value-like host
  types may opt into value equality, which must stay consistent with map-key
  lookup (§4.4). NaN rejection applies only to numeric keys, not host handles.
- **Display:** declared by the host type (default `<host TYPE>`).
- **First-class:** can be stored in variables/containers, passed, returned,
  captured by closures, and used as map keys according to their equality policy.

A host value type declares:

- **Display** — how the value prints and converts with `string()`.
- **Methods** — callable as `receiver.method(args...)` through the same method
  syntax as built-in types. Each method is classified read-only (evaluates the
  receiver by value, works on captured/imported bindings) or mutating
  (mutates the resource through the shared handle, like `cell.set`, without
  requiring a mutable place; §7.1). Property-style reads (`x.name` without a
  call) are available only if the host type opts in.
- **Explicit conversions** — the native API converts between Levitas values
  and Rust types explicitly, with errors reported as ordinary catchable Levitas
  errors (kind `"host"`/`"io"`, §6.2) rather than implicit coercions.
- **Safety at the boundary** — host handles are validated on every native
  call. Operations on a closed or invalid resource return an ordinary Levitas
  error rather than causing undefined behavior. Native code must uphold the
  same memory-safety standard as the runtime; any `unsafe` FFI glue is
  encapsulated and audited.

The Rust-side descriptor surface that declares these capabilities (methods,
property reads, equality policy, iterator opt-in, optional close) and the
reentrancy rule are specified in §10.6.

**Iterator protocol (opt-in).** A host value type may declare itself an
*iterator*: a stateful handle over a sequence of Levitas values. An iterator
host value has `type(it) == "host"`, is truthy, compares by identity, and
`copy()` returns the handle to the same iterator; every alias shares the same
iteration position (§10.4). It may be used as the iterable of `for` (§6.1)
and exposes the protocol method:

- `it.next()` — 0 arguments. It is a mutating host method through the shared
  handle (like `cell.set`), so it works on captured, imported, or otherwise
  read-only bindings and on temporaries without requiring a mutable place
  (§7.1). Each call advances the iterator by one step:
  - **element produced:** returns the 2-element list `[true, value]`. `value`
    may be any Levitas value, including `none`.
  - **exhausted:** returns `[false, none]`. Exhaustion is sticky: every later
    call returns `[false, none]` (unless the iterator is closed).
  - **failure:** raises an ordinary catchable error (for example kind `"io"`
    or `"host"`, §6.2). A failure is never reported as a done pair.
  - **closed or invalid handle:** raises an ordinary catchable error (§10.4);
    in particular `next()` on an iterator after an explicit `close()` (for
    host types that provide one) is an error, not done.
  - Arity errors follow the method convention of §7.1.

The `[ok, value]` pair is the script-facing shape only, designed for the
existing list/destructuring conventions: `[ok, v] = it.next()`, then
`if ok { ... }`. `none` is never overloaded as a done marker. The native
iterator step returns an optional value plus a possible error
(`Option<Value>` / `Result<...>` in Rust), and `for` drives the native step
directly without allocating a pair per element.

Iterators are single-pass and stateful: there is no restart, rewind, length,
or membership operation. `length(it)` is an ordinary type error and
`enumerate(it)` rejects host values like any other
non-list/string/map/bytes argument. Language-level generators (`yield`) are not part of the language yet
(§14.2); if added, a generator value implements this same protocol, so `for`
and iterator consumers accept it without new rules. The exact standard-library
helpers built on top of this protocol (for example collecting an iterator to a
list, or lazy `map`/`filter`/`take` adapters) are part of the standard-library
API, not of this protocol.

### 10.4 Identity, copy, mutation, and cycles

- **Handles, not deep copies.** Assigning, passing, capturing, storing, or
  calling `copy()` on a host value copies the handle, not the underlying
  resource. Native methods mutate the resource and the effect is visible
  through every handle to it. Copy-on-write applies to Levitas containers only:
  copying a list that contains a host handle copies the list, not the open
  resource.
- **Documented exception, alongside shared runtime handles.** Cells, tasks,
  channels, and host values are explicit shared handles in the language:
  aliases never observe mutations of Levitas containers, but they do observe
  interior/state/resource-level effects performed through shared handles.
  Copying a container holding a shared handle copies only the container.
- **Resource lifecycle.** Native objects follow Rust ownership and
  deterministic drop where possible; dropping the last handle runs the Rust
  destructor and releases the resource. Host types that manage external
  resources may expose an explicit `close()` method; operations on a closed or
  invalid handle return an ordinary catchable error. No general tracing GC is
  introduced; the scoped shared-handle collector (§10.5, §10.7) treats host
  values as opaque leaves.
- **Leak-free ownership.** Script callbacks or closures stored inside host
  objects must not create reference-count cycles that leak. The host API
  (§10.6) stores script callbacks only through weak, scope-owned `Callback`
  handles created by `HostContext::callback`. Dropping the last handle to a
  host value runs the type's Rust destructor and releases the resource;
  explicit `close()` releases it earlier. Weak/scope-owned
  callback handles also guarantee host objects cannot participate in
  uncollectable Rc cycles with closures or cells. Task frames/results, channel
  queues, and shared handles that can form cycles are covered by the scoped
  collector described in §10.5 and §10.7.
- **Stress-tested.** Long-running collection cycles, repeated host-handle
  creation and destruction, callback registration, and module initialization
  are covered by leak-regression tests (§13.5).

### 10.5 Standard library modules

Bundled modules under `std` are committed parts of the standard library. Each
module is a separate capability: an embedder enables the modules it wants
(§10.6), and all are implemented in Rust, lazily initialized on first import,
and cost nothing when unused.

**Bundled modules**

- **`std.cell`** — explicit shared mutable boxes:
  - Construction: `from std.cell import cell`; `c = cell(initial)` returns a new
    cell handle containing `initial` (any value, including lists/maps/closures/
    other cells).
  - Methods: `c.get()` (read-only) returns the current value; `c.set(v)`
    (returns `none`) stores `v` in the cell's interior. `set` mutates through
    the shared handle, not through the variable binding, so `c.set(v)` works on
    captured, imported, or otherwise read-only bindings and on temporaries
    without requiring a mutable place (§7.1).
  - Type, display, truthiness: `type(c) == "cell"`; truthy (only `false`/`none`
    are falsy); Display and Repr are always the atomic `<cell>` and never
    descend into the contents, so `c.set([c]); print(c)` is cycle-safe.
  - Identity and copy: cells compare by handle identity (`Rc::ptr_eq`):
    `c == c.copy()` is true, two separately created cells are never equal even
    with equal contents. Assignment, parameter passing, returning, closure
    capture, and `copy()` copy the handle to the same cell; all aliases observe
    `set()` changes.
  - **Cycle collection:** every possible reference cycle in Levitas must pass
    through at least one shared handle: a `cell`, a `task` (its frame,
    result, or awaiter graph), or a `channel` (its queue, snapshots, or waiter
    graph). Copy-on-write lists, maps, records, enums, bytes, strings, errors,
    and by-value closures form a strict DAG without shared handles. Scripts
    that never create a cell, task, or channel therefore pay **zero**
    collection cost and normal values carry **zero** GC header bytes.
    - The isolate-local **scoped collector** reclaims cycles rooted at cells
      and local task handles: during a sweep it performs trial-decrement across
      an index of reachable nodes, including live and suspended task
      frames/results/waiters, using temporary external-reference counts, so
      intermediate containers, records, enums, closures, and tasks reachable
      from them (for example `b = [c]; c.set(b)`, `c.set([c])`, a cell stored
      in a record field, a closure stored in the cell it captures, or a task
      result holding a cell) are counted correctly without adding GC headers
      to ordinary values. Channel handles reachable from an isolate heap are
      opaque shared leaves to this collector and count as external references
      to the channel graph; when the local sweep drops one, the external
      reference is released.
    - Cycles spanning isolate boundaries can only pass through shared
      **channels**; they are reclaimed by the thread-safe channel-graph
      collector specified in §10.7 (mark from channels with external
      references through channel handles inside queued/waiting transfer
      snapshots, sweep unmarked channels and their snapshots). Isolate-local
      cycles and cross-isolate channel cycles share the same "no general GC,
      no GC headers on ordinary values" discipline.
    - Host values remain opaque leaves: neither collector traces through their
      internal state, and host objects keep script callbacks via
      weak/scope-owned handles (§10.4) so they cannot form hidden cycles.
  - A language-level capture sugar over cells is not committed; `std.cell`
    remains the only shared-state surface besides host values, tasks, and
    channels.
- **`std.task`** — cooperative async task control within the current isolate
  (§6.7, §10.7):
  - `spawn(task) -> task` starts an unstarted task as an owned child of the
    current task and queues it on the current isolate's FIFO ready queue.
  - `scope(callable, args...) -> task` returns a new unstarted task that runs
    `callable(args...)` as an explicit nested structured scope, adopting a
    returned task value as its result.
  - `shield(callable, args...) -> task` is like `scope`, but the task and its
    owned descendants are shielded from cancellation delivery for their
    lifetime; requests are recorded but masked, and awaiting a shielded task
    is not an interrupting cancellation point.
  - `cancel(task) -> none` records persistent (sticky) cooperative cancellation
    on a task and its owned descendants; unstarted tasks become cancelled
    without running, and repeated requests are idempotent. Each later
    unmasked cancellation point raises a fresh `"cancelled"` error.
  - `yield_now()` is an async operation resolving to `none`; awaiting it lets
    already-ready tasks in the isolate run first, unless the caller has a
    pending unmasked cancellation request, which raises cancellation instead.
- **`std.channel`** — bounded thread-safe communication channels (§10.7):
  - `channel([capacity]) -> channel` creates a channel; omitted/zero capacity
    is a rendezvous channel and a positive capacity is a bounded FIFO buffer.
    There are no unbounded channels.
  - Channel methods: `send(value)` (async), `receive()` (async, returns
    `[true, value]` or `[false, none]` once closed and drained), and
    `close()` (synchronous, idempotent).
  - Channel handles are shared handles usable within an isolate and across
    isolates; every send is a value-transfer boundary whose message is copied
    into an isolate-neutral snapshot according to §10.7, even when sender and
    receiver share an isolate (cells in a message become independent copies).
  - Channel send/receive operations are lazy tasks like other async methods,
    and they are the single-endpoint form of the runtime's atomic multi-wait
    registration capability; future select/race/timeout combinators use that
    capability rather than racing separate operation tasks (§14.2).
- **`std.isolate`** — parallel isolate capability (§10.7):
  - `spawn(callable, args...) -> task` creates a new isolate (fresh heap and
    module/native state) on a lazily created OS thread, transfers the callable
    and arguments by value, starts `callable(args...)` as the child isolate's
    root task, and returns a task handle in the caller's isolate representing
    its result or error. The returned task is owned by the caller's current
    task and obeys the same structured scope, `await`, and cancellation rules.
- **`std.time`** — wall-clock access (`unix`, `unix_ms`) and `sleep(ms)`,
  because the builtin `now()` is monotonic timing only; date
  formatting/parsing can be added later. `sleep(ms)` is an asynchronous
  bundled function returning a lazy task backed by a host async timer
  operation (not a blocking native call); awaiting it is a cancellation point
  and cancellation cancels the timer. It is the first concrete async
  standard-library capability for dogfooding the concurrency runtime; the CLI
  runtime supplies a small std-only timer driver lazily so no thread runs at
  startup when no sleep or other async host operation is pending.
- **`std.test`** — test registration and assertions used by `lv test`
  (§12.5): `from std.test import test, assert, assert_eq`; tests are
  `test("name", function() { ... })` (or an expression-bodied lambda such as
  `test("name", () => assert_eq(1 + 1, 2))`). Available only in test runs;
  never loaded or paid for during normal script startup. Not yet implemented in
  0.1.0 (§14.4).
- **`std.env`** — process-environment access: `get(name[, default])`,
  `has(name)`, `set(name, value)`, `remove(name)`, and `vars()`; see the
  detailed section below.
- **`std.process`** — running other programs as separate OS processes:
  `run(program[, args][, options])` and `shell(command[, options])` capture
  stdout/stderr as `bytes` and return a `ProcessResult` record;
  `spawn(program[, args][, options])` returns a local streaming `process`
  host handle; `which(program)` locates executables and `pid()` returns the
  current process id; see the detailed section below.

**`std.fs`**

Filesystem capability. Paths are strings interpreted with the platform's
native path rules; relative paths resolve against the process working
directory. All filesystem failures are catchable errors of kind `"io"`;
argument validation uses kinds `"type"`, `"value"`, and `"arity"`. Host
values created by this module use the local transfer policy: they are not
transferable across isolates or channels (§10.6, §10.7).

- **Path helpers:** `join(first, rest...) -> string` joins one or more path
  components with native separators; `basename(path) -> string` returns the
  final component (`""` for a root or empty path); `dirname(path) -> string`
  returns the parent path (`""` for a bare filename); `extension(path) ->
  string` returns the extension without the leading dot (`""` when absent).
- **Whole-file text and binary operations:** `read_text(path) -> string`,
  `write_text(path, text) -> none` (create/truncate),
  `append_text(path, text) -> none` (create/append),
  `read_bytes(path) -> bytes`, `write_bytes(path, data) -> none`, and
  `append_bytes(path, data) -> none`. Text operations require valid UTF-8;
  binary operations use `bytes` and never coerce strings. Argument types are
  checked explicitly (for example writing text requires a string and writing
  bytes requires `bytes`).
- **Paths and directories:** `exists(path) -> bool`; `remove(path) -> none`
  removes a file, symlink, or empty directory; `rename(from, to) -> none`;
  `list_dir(path) -> list` (also exported as `read_dir`) returns the
  directory entry names sorted lexicographically; `mkdir(path) -> none`
  creates one directory and `mkdir_all(path) -> none` creates missing
  parents; `cwd() -> string` returns the process current directory.
- **Standard error:** `stderr(args...) -> none` formats its arguments like
  `print` (Display form joined by spaces, trailing newline, flushed) and
  writes them to the interpreter's standard error instead of standard output.
  Console stdout/stdin remain the builtins `print` and `input`.
- **File handles:** `open(path[, mode]) -> file` opens a local host value
  with `type(f) == "host"`, identity equality, display `<file PATH>`, and
  property `path`. The optional mode is `"r"` (default, read-only),
  `"w"` (write-only, create/truncate), `"a"` (write-only, create/append),
  `"r+"`, `"w+"`, or `"a+"` (read/write); any other mode is a
  `"value"` error. Methods: `read([count]) -> bytes` reads at most
  `count` bytes (all remaining bytes when omitted; `count` follows the
  integer rule and must be non-negative); `read_text() -> string`;
  `read_bytes() -> bytes`; `read_line() -> string | none` returns one line
  without its `\n` or `\r\n` terminator, or `none` at EOF;
  `write_text(text) -> none`; `write_bytes(data) -> none`;
  `flush() -> none`; `lines()` and `chunks(size)` return streaming
  iterators sharing the handle's current position; and `close() -> none`
  is idempotent and releases the OS file. After `close()` every method or
  property read through any alias raises a `"host"` error; reading a
  write-only handle or writing a read-only handle raises an `"io"` error.
  Text reads and `read_line()` reject invalid UTF-8 with `"io"`.
- **Streaming reads:** `lines(path) -> host` and
  `chunks(path, size) -> host` return iterator host values (§10.3) that own
  their read file. `lines` yields each line as a string with the trailing
  `\n` or `\r\n` removed (an empty file yields nothing; a final line
  without a newline is yielded). `chunks` requires a positive integer
  `size` under the integer rule and yields `bytes` chunks of at most
  `size` bytes, with a shorter final chunk at EOF and no empty trailing
  chunk. Both iterators expose `next()` and `close()`; exhaustion is
  sticky, a read or UTF-8 failure raises `"io"` from the next step rather
  than reporting done, and releasing the last handle (including leaving a
  `for` loop, §6.1) closes the file deterministically.

**`std.math`**

Exact integer helpers and a few rounding functions that the core operators
and builtins do not provide. Pure value functions; no host values.

| Export | Arity | Returns | Semantics / errors |
|---|---|---|---|
| `pi` | — | number | Constant π as a float (exported constant value). |
| `e` | — | number | Constant e as a float (exported constant value). |
| `idiv(a, b)` | 2 | number | Exact floor division. Both arguments must satisfy the integer rule (§5.7, label `idiv() argument`). Returns the exact integer `floor(a / b)` (rounded toward negative infinity). Zero divisor: `division by zero` (kind `"zero_division"`). `idiv(i64::MIN, -1)` raises `integer overflow` (kind `"value"`). |
| `divmod(a, b)` | 2 | list | Floor-division pair `[q, r]` of exact integers with `q = idiv(a, b)` and `r = a - q * b`, so `r` has the sign of `b` (or is 0). Argument, zero-divisor, and overflow rules as for `idiv` with label `divmod() argument`. |
| `floor(x)` | 1 | number | Exact integer greatest integer ≤ `x`; integers are returned unchanged. Non-number: `floor() argument must be a number, got TYPE` (kind `"type"`). A float that is NaN, infinite, or whose result lies outside the `i64` range: `cannot convert number to integer` (kind `"value"`). |
| `ceil(x)` | 1 | number | Exact integer least integer ≥ `x`; same rules and errors as `floor`, with `ceil()` in messages. |
| `round(x)` | 1 | number | Exact integer nearest to `x`, ties rounding away from zero (`round(2.5) == 3`, `round(-2.5) == -3`); same rules and errors as `floor`, with `round()` in messages. |

- Examples: `idiv(7, 2) == 3`, `idiv(-7, 2) == -4`, `divmod(-7, 2) == [-4, 1]`,
  `divmod(7, -2) == [-4, -1]`, `[q, r] = divmod(a, b)`.
- Integral floats are accepted by the integer rule: `idiv(7.0, 2) == 3`.
  Fractional or non-finite floats fail with `idiv() argument must be an
  integer` (kind `"type"`).
- Further float functions (trigonometry, logarithms, `is_nan`, ...) are not
  part of the v1 surface; they can be added later without breaking existing
  code.

**`std.json`**

JSON parsing and serialization over core values. Exports: `parse` and
`stringify`.

**`parse(text)`** — 1 argument, must be a string (`parse() argument must be a
string, got TYPE`, kind `"type"`). Accepts any RFC 8259 JSON value as the
top-level value, with optional surrounding JSON whitespace (space, tab, LF,
CR); trailing non-whitespace is an error.

- JSON → Levitas mapping:
  - `null` → `none`; `true`/`false` → bool;
  - array → list; object → map with string keys in source order;
  - string → string, with escapes `\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`,
    `\t`, `\uXXXX` decoded. A `\u` escape pair that forms a UTF-16 surrogate
    pair decodes to the one Unicode scalar value it encodes; a lone high or
    low surrogate is an error (Levitas strings hold scalar values). Unescaped
    control characters U+0000–U+001F are errors; non-ASCII characters pass
    through as-is;
  - number: a token with no fraction and no exponent (`0`, `-12`, `42`) that
    fits the `i64` range becomes an exact integer; any other number becomes a
    float parsed to the nearest `f64`. An integer token outside the `i64`
    range, or a float that overflows to infinity, is an error (no silent
    precision loss).
- Duplicate object keys follow the map-literal folding rule (§4.8): the key
  keeps its first position and the last value wins.
- `parse` always returns core values: lists, maps, strings, numbers, bools,
  and `none`. It never creates records or other types.
- **Errors:** every failure to produce a value raises a catchable error of
  kind `"parse"` (a non-string argument is kind `"type"`): syntax errors, bad
  escapes, lone surrogates, unescaped control characters, out-of-range
  numbers, trailing data, and nesting deeper than the limit. Messages report
  the position (line and column) where the problem was found; wording is
  non-contractual.
- **Nesting limit:** `parse` rejects input nested deeper than **256** levels
  (arrays/objects) with `JSON nesting is too deep (limit 256)` (kind
  `"parse"`) instead of risking stack exhaustion; it is always a catchable
  error, never a crash.

**`stringify(value)`** — 1 argument of any type. Produces compact JSON text
with no insignificant whitespace (no spaces after `,` or `:`); object keys
keep their insertion or declaration order.

- Levitas → JSON mapping:
  - `none` → `null`; bool → `true`/`false`;
  - exact integer → decimal integer token;
  - float → a JSON number token that parses back to the same `f64`: the
    shortest round-trip decimal form, always containing a `.` or an exponent
    so it re-parses as a float (`2.0`), with `-0.0` preserved; NaN and
    ±infinity cannot be represented and are errors;
  - string → JSON string: `"` and `\` escaped, `\b`, `\f`, `\n`, `\r`, `\t`
    as short escapes, other control characters U+0000–U+001F as `\u00XX`
    (lowercase hex), all other characters emitted as UTF-8 (`/` is not
    escaped);
  - list → JSON array; map → JSON object in insertion order, and **keys must
    be strings** (any other key type is an error); record → JSON object with
    its field names as keys in declaration order, recursively serializing
    field values;
  - values with no JSON form — errors, functions/builtins, record type
    values, enum values, enum type values, bytes, cells, tasks, channels, host
    values, module namespaces — are errors; cells, tasks, channels, and host
    handles are never traversed. Enums have no JSON form because JSON has no
    sum type: pattern-match and build a map or record explicitly to serialize
    one. Bytes have no JSON form: convert them explicitly (for example with
    `b.hex()` or `b.decode()`) before serializing.
- **Errors:** unrepresentable values raise a catchable error of kind
  `"value"` (for example `cannot serialize NaN as JSON`, `cannot serialize
  map with non-string key as JSON`, `cannot serialize enum as JSON`,
  `cannot serialize bytes as JSON`, `cannot serialize task as JSON`,
  `cannot serialize channel as JSON`, `cannot serialize host as JSON`); wording
  is non-contractual. Arity errors follow the uniform message of §8.
- **Nesting limit:** values nested deeper than **256** levels are rejected
  with `JSON nesting is too deep (limit 256)` (kind `"value"`), never a stack
  overflow.
- **Round-trip:** `parse(stringify(v)) == v` for JSON-representable values
  built from `none`, bools, strings, exact integers, finite floats, lists,
  and string-keyed maps. Records serialize as objects and therefore parse
  back as maps (JSON has no record type): `stringify(Point { x: 1, y: 2 })`
  is `{"x":1,"y":2}`, and parsing it yields a map, never a `Point`. `parse`
  never produces enum values or bytes values.

Example:

```levitas
from std.json import parse, stringify

data = parse('{"name": "ada", "scores": [1, 2.5, null]}')
print(data.name)                          // ada
print(stringify(Point { x: 1, y: 2 }))    // {"x":1,"y":2}
```

**`std.env`**

Process-environment capability. Environment variables are Unicode strings
owned by the process: all interpreters and isolates in the same process see
the same environment, and mutations made through this module are visible to
later calls and to child processes started afterwards. Name matching follows
platform rules (case-sensitive on Unix-like systems, case-insensitive on
Windows). All functions are synchronous and create no host values. Argument
validation uses kinds `"type"`, `"value"`, and `"arity"`; environment data
that is not valid Unicode raises kind `"io"`; an operating-system failure to
update the environment raises kind `"host"`.

- **Names and values:** a variable name is a string that is non-empty and
  contains neither `=` nor NUL (`\0`); every function that takes a name
  enforces this rule (`"value"` error when violated). Values are strings;
  they may be empty but must not contain NUL. There is no implicit coercion
  to or from strings.
- **`get(name[, default]) -> string | any`:** returns the value of `name` as
  a string. When `name` is absent, returns `default` unchanged if supplied
  (of any type), or `none` otherwise. An existing empty variable returns
  `""`, not the default. If the stored value is not valid Unicode, raises
  kind `"io"`.
- **`has(name) -> bool`:** returns `true` when `name` exists in the
  environment (including a variable with an empty or non-Unicode value), and
  `false` otherwise.
- **`set(name, value) -> none`:** creates or replaces `name` with string
  `value` (which may be empty). `value` must be a string (`"type"` error
  otherwise) and must not contain NUL (`"value"` error). The update is
  process-global and visible to subsequent `get`/`has`/`vars` calls and to
  child processes started later.
- **`remove(name) -> bool`:** removes `name` if present and returns `true`;
  returns `false` without error when `name` is absent. Removal is
  idempotent.
- **`vars() -> map`:** returns a fresh snapshot map from variable names to
  their string values, with keys sorted in ascending Unicode code-point order
  (the same order as sorted UTF-8 strings). Later environment changes do not
  affect the snapshot, and mutating the returned map does not affect the
  environment. Entries whose names violate the name rule (for example
  Windows' hidden `=C:` drive entries) are omitted. If any variable name or
  value is not valid Unicode, raises kind `"io"`.
- **Concurrency:** environment mutation is process-global; isolates in the
  same process observe each other's changes (this module creates no values
  subject to transfer snapshots). Access made through `std.env` is
  serialized internally so concurrent script calls do not race; embedders
  that access the process environment from other native threads while
  scripts mutate it must synchronize with script execution (on non-Windows
  platforms C `setenv` is not thread-safe).
- **Errors:** wrong argument types raise `"type"` (`NAME() ARG must be a
  string, got TYPE`); invalid names and values raise `"value"`; wrong arity
  and keyword arguments follow the uniform rules of §8.

Example:

```levitas
from std.env import get, has, set, remove, vars

home = get("HOME", "")          // "" when unset; any default value works
set("APP_MODE", "debug")        // string value only; process-global
print(has("APP_MODE"))          // true
print(get("APP_MODE"))          // debug
print(remove("APP_MODE"))       // true
print(remove("APP_MODE"))       // false (idempotent)
print(vars().has("HOME") == has("HOME")) // snapshot map; sorted keys
```

**`std.process`**

Process-spawning capability. Programs are started with a **direct argv and no
shell by default**; shell interpretation happens only through the explicit
`shell` function. All functions are synchronous and block the calling isolate
thread (there are no async process operations). Process and stream handles are
local host values (local transfer policy; not transferable across isolates or
channels, §10.6, §10.7). Argument validation uses kinds `"type"`, `"value"`,
and `"arity"`; operating-system failures raise `"io"`; using a closed stream
handle raises `"host"`; a failed `check` option raises `"process"`.

**Invocation and options.** `run(program[, args][, options])` and
`spawn(program[, args][, options])` take a non-empty `program` string without
NUL and an optional list of string arguments (each without NUL). When the
second argument is a map it is the options map instead of positional `args`
(and the map may contain an `args` key); otherwise the second argument is the
argument list and the optional third is the options map. Supplying `args`
both positionally and in options is a `"value"` error. `shell(command[,
options])` takes a non-empty command string without NUL and an optional options
map (no `args` option). Options are a map with string keys; unknown options are
`"value"` errors. Supported options:

| Option | Functions | Meaning |
|---|---|---|
| `args` | `run`, `spawn` | List of string arguments (alternative to the positional list). |
| `cwd` | all | Working-directory string (non-empty, no NUL). Relative paths resolve against the process current directory. |
| `env` | all | Map of string names to string values overlaid on the inherited environment. Names are non-empty and contain neither `=` nor NUL; values must not contain NUL. |
| `clear_env` | all | Bool (default `false`). When true, the child starts with an empty environment before `env` is applied. |
| `stdin` | `run`, `shell` | String or `bytes` data written to the child's stdin, which is then closed; `none` or omission gives the child a closed (null) stdin. Child output capture is always concurrent with stdin writing. |
| `stdin`, `stdout`, `stderr` | `spawn` | Stream mode: `"pipe"` (default), `"inherit"` (the parent OS process's standard stream), or `"null"`. Any other string is a `"value"` error. |
| `timeout_ms` | `run`, `shell` | Non-negative integer (integer rule, §5.7) in milliseconds. If it expires, the child process tree is killed and reaped and the result has `timed_out: true`, `exit_code: none`, and `success: false`; already-captured output is retained. |
| `check` | `run`, `shell` | Bool (default `false`). When true and the result is not successful (non-zero exit, signal termination, or timeout), raises a catchable error of kind `"process"` describing the failure. |

Without `clear_env`, the child inherits the current process environment,
including mutations made through `std.env` before the call. Side-effect-free
option validation precedes spawning; a pending unmasked cancellation request
at the call prevents spawning and raises `"cancelled"`.

**`shell(command[, options]) -> ProcessResult`.** Runs the command string
through the system shell: `/bin/sh -c COMMAND` on Unix-like systems, and
`%COMSPEC% /C COMMAND` (falling back to `cmd.exe`) on Windows. It accepts the
same options as `run` except `args`, and has the same capture, stdin,
timeout, and `check` behavior. No other function ever uses a shell.

**`ProcessResult` record.** `run` and `shell` (and `wait_with_output`) return
a record whose type name is `ProcessResult` with fields, in order:

- `exit_code`: exact integer exit code for a normal exit, or `none` when
  terminated by a signal or when `timed_out` is true.
- `signal`: the terminating Unix signal number (exact integer), or `none`
  otherwise (always `none` on Windows).
- `success`: bool, true only for a normal exit with code 0 and not timed out.
- `timed_out`: bool, true when a timeout expired and killed the child.
- `stdout`: `bytes` captured from the child's standard output.
- `stderr`: `bytes` captured from the child's standard error.

Output is always captured as `bytes`, never implicitly decoded or required to
be UTF-8; scripts call `.decode()` when it is text. Capturing uses concurrent
readers for both output streams and an optional stdin writer, so a child that
writes more than an OS pipe buffer to either stream (or reads stdin) does not
deadlock `run`. A broken pipe when writing stdin (for example because the
child exited without reading all input) is ignored. Non-zero exits and
signals are ordinary result values unless `check: true` is set.

**`spawn(program[, args][, options]) -> process`.** Starts the program and
returns a local host value of type name `"process"` (display
`<process PROGRAM>`). It accepts `args`, `cwd`, `env`, `clear_env`, and the
three stream-mode options. Aliases of a process handle compare equal and share
the same child state. Properties:

- `pid`: exact integer child process id.
- `stdin`: a `process_input` host stream when stdin mode is `"pipe"`, else
  `none`. Display `<process stdin>`.
- `stdout` / `stderr`: a `process_output` host stream when the mode is
  `"pipe"`, else `none`. Display `<process stdout>` / `<process stderr>`.

Methods:

- `wait([timeout_ms]) -> ProcessStatus`: waits for the child and returns a
  `ProcessStatus` record with fields `exit_code`, `signal`, `success`, and
  `timed_out` (same meanings as in `ProcessResult`). The first wait stores
  the status; later calls return the cached status immediately. If an optional
  non-negative integer `timeout_ms` expires first, the child's process tree is
  killed and reaped and the status has `timed_out: true`, `exit_code: none`,
  `success: false`. Waiting does not close or drain the stream handles.
- `kill() -> none`: kills the child's process tree and reaps the child if it
  is still running; idempotent. A subsequent `wait()` returns the resulting
  status. On Unix the child is killed by signal (typically `signal: 9`,
  `exit_code: none`); on Windows the OS termination exit code is reported.
- `wait_with_output([timeout_ms]) -> ProcessResult`: closes stdin, drains any
  remaining piped stdout and stderr concurrently (streams not configured as
  pipes or already closed contribute `b""`), waits with the optional timeout,
  and returns a `ProcessResult`. Bytes already consumed through stream
  methods are not included again; unread buffered bytes are included.

**Stream handles.** A process's stdin/stdout/stderr pipes are shared handles
(aliases compare equal and observe the same position and closed state). Closing
a stream through any alias closes it for all aliases; close is idempotent.
After close, stream operations raise kind `"host"`.

- `process_input`: `write_text(text) -> none` (string), `write_bytes(data) ->
  none` (`bytes`), `flush() -> none`, and `close() -> none`. Writing after
  the child closes its end is a catchable `"io"` error.
- `process_output`: `read([count]) -> bytes` reads at most `count` bytes
  (omitted reads all remaining bytes; `count` follows the integer rule and
  must be non-negative), `read_bytes() -> bytes` reads to EOF,
  `read_text() -> string` reads to EOF and rejects invalid UTF-8 with
  `"io"`, `read_line() -> string | none` returns one line without its `\n`
  or `\r\n` terminator (or `none` at EOF; invalid UTF-8 is `"io"`),
  `lines()` yields string lines and `chunks(size)` yields `bytes` chunks of at
  most `size` bytes (`size` is a positive integer), and `close() -> none`.
  `lines()` and `chunks(size)` return local host iterators with the `next()`
  / `close()` protocol of §10.3, like `std.fs` iterators; they share the
  output handle's position, closing them closes the underlying output stream,
  and exhaustion is sticky. For large captured output prefer `run` or
  `wait_with_output` (which drain both pipes concurrently) over sequentially
  reading two spawn pipes.

**Lifecycle and cancellation.** Dropping the last `process` handle kills and
reaps a still-running child and its process tree, so a forgotten `spawn` does
not leak a running process or a zombie; dropping stream handles closes their
pipe ends. On Unix a spawned child starts in its own process group and on
Windows the descendant tree is terminated, so `kill`, `timeout_ms`,
cancellation, and drop also stop grandchildren that could otherwise keep the
captured pipes open. Waits poll the child, so a pending unmasked cooperative
cancellation request kills/reaps the process tree and raises the standard
`"cancelled"` error (`task cancelled`). Process calls create OS reader/writer
threads only when invoked; module registration starts no threads or children.

**`which(program) -> string | none`.** Locates an executable without running
it. `program` must be a non-empty string without NUL. A program containing a
path separator (or a Windows drive/root) is checked directly; otherwise each
`PATH` directory is searched in order. On Windows a name without an extension
is tried with the extensions in `PATHEXT` (default `.COM;.EXE;.BAT;.CMD`); on
Unix-like systems the candidate must be a regular file with an execute bit.
Returns the first matching path string, or `none`. A matching non-Unicode path
raises `"io"`.

**`pid() -> number`.** Returns the current process id as an exact integer.

Examples:

```levitas
from std.process import run, shell, spawn, which, pid

r = run("git", ["status", "--short"], {"cwd": "/repo"})
if r.success {
  print(r.stdout.decode())
} else {
  print(r.exit_code, r.stderr.decode())
}

binary = run("cat", ["image.bin"])
data = binary.stdout                 // bytes; child output need not be UTF-8

count = shell("printf 'a\\nb\\n' | wc -l")
r = run("worker", ["--once"], {
  "stdin": "request text\n",
  "env": {"APP_MODE": "fast"},
  "timeout_ms": 5000,
  "check": true,
})

p = spawn("filter")
p.stdin.write_text("hello\n")
p.stdin.close()
lines = []
for line in p.stdout.lines() { lines.append(line) }
status = p.wait()
print(lines, status.exit_code, status.success)
```

**Planned bundled modules (not yet implemented; scope decided, APIs designed when implemented)**

Each module is one capability, so embedders can enable or disable it
independently (§10.6). All are bundled into the `lv` binary and lazily
materialized on first import (§10.6); their exact exports are decided module
by module in later passes and added here as normative sections.

- `std.random` — random numbers from a per-interpreter RNG created by the
  module init hook (§10.6) (for example `random()`, `integer(lo, hi)`,
  `choice(list)`, `shuffle`).
- `std.regex` — phase 2, after the v1 modules: compiled regular expressions
  as host values, with match iterators, captures, and replacement.

**Dropped or deferred module ideas**

- `std.os` — rejected: an umbrella module mixes unrelated capabilities
  (environment, process spawning, filesystem, platform details) and defeats
  per-module capability scoping.
- `std.io` — not a v1 module: console output/input is covered by `print` and
  `input`, files/streams by `std.fs` and the iterator protocol, and standard
  error output by `std.fs.stderr`.
- `std.collections` — dropped: no speculative container API before concrete
  needs or a `set` type exist.
- `std.net` — not in v1; if added later it is its own capability module,
  never part of an `os` module.

### 10.6 Rust host API and embedding

The Rust-facing API has two consumers: native modules (bundled `std.*` modules
and modules registered by an embedder) and applications embedding the
interpreter. Both use one shared contract, defined next to `Value`
in `levitas-core` (a `host` module). It requires no external dependencies and
no `unsafe` code (§1.3). Native modules depend only on `levitas-core`, never on
engine internals (frames, bytecode), keeping native modules decoupled from
VM implementation details (§13.4). The engine supplies the implementation of
the contract; native code never constructs or touches engine state directly.

**Call contract**

- **One ABI for native callables.** Every synchronous native function has the
  shape `fn(&mut dyn HostContext, &[Value]) -> NativeResult`, where
  `NativeResult = Result<Value, HostError>`. Exported module functions and
  host-value methods use this shape; arguments and results are ordinary `Value`
  handles, passed without deep copies (COW handles, §10.4). An async native
  callable is declared separately in the module/host-type descriptor (§10.7):
  calling it behaves like calling an `async function` (returns an unstarted
  lazy `task`); when the task starts, the bridge validates arity and invokes
  the native producer to create a host operation (`HostOp`) implementing
  `poll(context) -> Poll<NativeResult>` and `cancel()`. The operation runs
  on the calling isolate's thread; its waker is `Send + Sync` and may be
  triggered from any thread to append the owning task to the ready queue. A
  host operation must not call back into the engine from `poll`/`cancel` and
  must not retain strong `Value` handles after the producer returns: convert
  arguments to owned host data before returning `Pending` (or return an
  immediately ready result). When a pending cancellation is delivered to a
  task whose operation is being started or is pending (the task is not
  shielded), the runtime calls `cancel`, drops the operation, and resumes the
  task with the `"cancelled"` error; a cancellation request that arrives while
  the task is shielded is recorded but does not cancel the in-flight
  operation while shielding remains active. `cancel` and `Drop` must release
  all host resources deterministically and leave no script callbacks or
  background work referencing isolate state.
  Synchronous native calls execute to completion without suspending; they
  should be short and must not block waiting for other tasks or long-running
  work (expose waiting work as an async host operation instead).
- **Errors are values.** `HostError` carries a `kind` (a stable Levitas error
  kind such as `"io"`, `"host"`, `"type"`, or `"parse"`, §6.2) and a
  human-readable `message`. Returning `Err` raises a catchable `error` value
  at the script call site with that kind and message; `Ok` allocates no error.
  Rust panics are not an error mechanism: native code returns `HostError`
  instead of panicking.
- **Arity is declared, checked by the bridge.** Every callable carries
  `Arity` metadata — `Exact(n)`, `Range(min, max)` with optional `max`, or
  `Any`. Before invoking the native function, the bridge checks the argument
  count and emits the uniform messages of §7.1 and §8
  (`NAME() expects ARITY argument(s), got N`). Native code can assume the
  declared count. Native functions and host-value methods are positional-only;
  keyword arguments are supported only by user-defined functions and lambdas
  (§6.3).
- **`HostContext`** is the only window from native code back into the engine:
  - `call(callee, args)` invokes a Levitas callable with positional arguments
    only. If the callee is a user-defined function or lambda, omitted optional
    parameters receive their call-time defaults (§6.3); keyword arguments are
    not part of the native call contract, and native functions, host-value
    methods, and built-in callables are positional-only. A runtime error
    raised by the callee crosses back as `HostError` with the same kind and
    message; returning it unchanged re-raises an equal error value in the
    script. Calling an async function through `call` returns an unstarted task
    value and does not execute its defaults or body.
  - `check_cancelled()` reports whether cancellation is currently deliverable
    to the executing task: it returns `Ok(())` when no request is pending or
    the task is shielded, and `Err(HostError)` with kind `"cancelled"` and
    message `task cancelled` when an unmasked cancellation request is pending.
    Long-running synchronous native functions should call it at safe points;
    returning that error propagates it as the cancellation delivery. A native
    call that never checks or returns cannot be interrupted mid-call (§6.7).
  - `callback(callee)` returns a `Callback`: a **weak, scope-owned handle**
    that may be stored inside host objects. It keeps no strong reference to
    the callee or the interpreter, so storing it cannot form an `Rc` cycle
    (§10.4). `invoke(&callback, args)` calls it while its interpreting scope is
    alive; after that scope or interpreter is gone it returns a catchable
    `"host"` error. A callback is bound to the isolate/scope that created it:
    invocation from another isolate or another thread returns a catchable
    `"host"` error. Storing a strong closure `Value` inside a host object is
    not possible through the API.
- **Explicit, checked conversions.** Converting between `Value` and Rust types
  is explicit and never coerces: `i64` accepts exact integers only, `f64`
  numbers, `bool` booleans, `String`/`&str` strings, `Vec<u8>`/`&[u8]` bytes
  (strings and bytes never convert into each other implicitly); lists and maps
  go through validating helpers. A failed conversion returns `HostError` of kind
  `"type"` following the wording conventions of builtins. Construction uses
  runtime-checked constructors so value invariants hold (NaN-containing map
  keys are rejected, §4.8; whole-number float keys identify with equal
  integers, §4.4). Conversions never panic.

**Host type descriptors**

A host value type is declared by a descriptor built for a concrete Rust type
`T` (for example `HostType::new::<FileHandle>("file")`) and stored behind the
shared handle of §10.3. Each isolate is single-threaded; for a **local** host
type (the default transfer policy) `T` keeps mutable state in
`RefCell`/`Cell` fields and host values are neither `Send` nor transferable
across isolates. A descriptor declares:

- **Type name** — used as the default display `<host NAME>` and in diagnostics.
- **Display** — a function `fn(&T) -> String`; defaults to `<host NAME>`.
- **Methods** — name, `Arity`, classification as read-only, mutating, or
  async (§7.1, §10.7), and the native function or async host-operation
  producer. Methods are looked up in the type's static descriptor; mutating
  host methods act through the shared handle and never require a mutable
  place (§10.3).
- **Property reads** — opt-in `x.name` reads (§10.3), each declared with a
  native read function.
- **Equality policy** — identity (same handle) by default. A value-equality
  type must supply both an equality function and a hash function consistent
  with §4.4 and §4.8, so its values behave correctly as map keys; a
  value-equality type without a hash function is rejected at registration.
- **Iterator opt-in** — a step function
  `fn(&T) -> Result<Option<Value>, HostError>` declares the host type an
  iterator and implements the protocol of §10.3. The bridge supplies the
  script-visible `next()` pair shape (`[true, value]` / `[false, none]`,
  sticky exhaustion, failures raised as errors) and lets `for` call the step
  directly without allocating a pair (§6.1).
- **Optional close** — a close function `fn(&T) -> Result<(), HostError>`
  makes handles closable. Closed state is tracked on the shared handle: once
  `close()` has returned (whether `Ok` or `Err`), every later method call,
  property read, and iterator step through any alias raises a catchable
  `"host"` error, while a repeated `close()` is an allowed no-op returning
  `none`. A type without a close function has no explicit close; dropping the
  last handle releases it (§10.4).
- **Transfer policy** — `Local` (default): the handle belongs to one isolate
  and is rejected by isolate spawn, isolate results, and channel sends.
  `Transfer`: the descriptor supplies host-provided copy/transfer logic
  producing an independent local handle in the destination isolate (source and
  destination do not share mutable state; transfer errors are catchable
  `HostError`s and abort the transfer atomically). `Shared`: the resource is
  thread-safe and accessible from multiple isolates through a shared handle;
  the descriptor requires `Send + Sync` state with internal synchronization,
  and script callbacks stored by the type remain bound to their originating
  isolate (§10.7).

**Reentrancy rule (required for safety).** Native code must not hold a
`RefCell` borrow guard, a `Mutex`/`RwLock` guard on a shared host object, or
comparable exclusive borrow of host-object state across a call into the
engine (`HostContext::call`, `invoke`, or anything that may run script code
or re-enter the same object), nor return while still holding such a guard
across a `Pending` host-operation poll. A script callback may legally call
back into the same handle, and a held borrow would panic on double borrow or
deadlock a shared handle. The required pattern is: borrow → copy out what is
needed → release the borrow → perform I/O or the engine call → re-borrow →
store the result. The rule is part of the host API contract and is covered by
reentrancy tests in the standard library and conformance suite (§13.5).

**Native module definitions**

Native modules are compiled into the interpreter binary or the embedding
application (§10.2), or delivered as dynamically loaded plugins (§10.8); all
use the same contract. A module is declared through a `NativeModule`
descriptor/builder that lists, without executing anything:

- its dotted module name (for example `std.math` or `myapp.fs`);
- exported functions (name, `Arity`, synchronous or asynchronous native
  callable) and exported constant values;
- the host types it declares (their descriptors).

Registration and loading rules:

- **Validated at registration.** `std` and `std.*` names are reserved for
  bundled modules and rejected for embedder-registered modules (§10.2);
  duplicate module names, duplicate export names within a module, and export
  names that are not valid Levitas identifiers (§2.4) are rejected. Exports
  whose name begins with `_` are private: they do not appear in the module
  namespace, and `from ... import` reports the §11.5 privacy error.
- **Lazy materialization.** Registration only records descriptors: it
  allocates no namespace and runs no module code, so an unimported module costs
  nothing at startup (§13.3). The first import of a module (during the static
  loading phase of §9.5) initializes it once per interpreter. A module that
  needs per-interpreter state supplies an init hook that runs once and returns
  its exports; otherwise the declared exports are materialized directly.
  Initialization failure aborts loading before the importing module's body
  runs. The exports are then frozen in a namespace exactly like a file module
  (§9.3). One function value is created per export per interpreter, so
  namespace access and `from` imports yield the same function handle and
  identity equality holds across them.
- **No hidden global state.** Native modules keep state only in host values,
  `std.cell` handles, or Rust state owned by their exported function values
  for that isolate's lifetime. Module descriptors are immutable and shareable
  across isolates; per-isolate state is created by the module init hook when
  the module is materialized in each isolate. Module initialization spawns no
  threads and starts no background work (§13.3); OS threads are created only
  by an explicit isolate spawn.
- **Native function values** have `type() == "function"` and display as
  `<native MODULE.NAME>` (for example `<native std.math.idiv>`).
- **Capability scoping** follows from registration and policy: an interpreter
  exposes exactly the bundled modules it was built with, the native modules
  the embedder registered, and — only when the embedder (or the official CLI)
  enables dynamic plugins — modules resolvable in the configured search
  directories (§10.2, §10.8); importing anything else is a module-not-found
  load error (§9.5).

**Embedding API**

The public `levitas` crate exposes the embedding API as a thin layer over the
same contract:

- An interpreter is created through a builder that selects which bundled
  standard-library modules are enabled (none, a subset, or all; the CLI binary
  enables all), registers additional native modules, optionally enables
  dynamic native plugins with an ordered list of search directories (disabled
  by default; §10.8), sets script arguments (`args()`, §8), provides standard
  I/O (used by `input`, `print`, and standard-library I/O), sets the project
  root for imports (§9.2), and supplies the host async-operation driver/reactor
  used to drive pending host operations and wake tasks. Capability-based
  sandboxing means a script can reach only what the embedder provided: with no
  modules enabled, registered, or plugin-enabled, only builtins exist.
- Entry points run a source string or a file as an entry module in the
  project-root environment, or load modules by name. Running drives the
  isolate's root task and executor to completion (including module top-level
  `await` and all owned child tasks) and produces either success or an
  uncaught-error report carrying the error kind, message, and source location
  (rendered as in §11.1). A script with no async/isolate work still runs on the
  calling thread with no executor thread or background service.
- `call_function(value, args)` calls a Levitas function value from Rust with
  positional arguments only (omitted optional parameters take their defaults,
  §6.3) and returns `NativeResult`; script errors cross the boundary as
  `HostError` with their original kind and message. Calling an async function
  returns its unstarted task value without running it; embedders that need to
  await/drive tasks use the isolate/executor entry points supplied by the
  runtime.
- Isolate spawning (§10.7) uses the same interpreter configuration for child
  isolates: enabled bundled modules, registered native module descriptors,
  dynamic plugin enablement and search directories, script arguments/standard
  I/O/project root, and host async driver. Embedders may intercept isolate
  creation to enforce resource limits or choose the OS thread policy while
  preserving isolate semantics.
- Function values remember the interpreter that defined them. Calling a
  function value through any other interpreter — including after its defining
  interpreter has been dropped — returns a catchable `"host"` error and never
  touches freed state, so retaining values past interpreter teardown cannot
  cause use-after-free.
- The semantics in this section are the settled design. Exact public Rust
  type, method, and module-path names may still be refined before 1.0 (§15.4).

### 10.7 Concurrency runtime, isolates, channels, and transfers

The runtime provides isolates, async tasks, channels, and the script-facing
`std.task`, `std.channel`, and `std.isolate` modules. Async/await, task
semantics, structured ownership, cancellation, and scheduling are specified in
§6.7; this section specifies the runtime boundary, values crossing it, the
module APIs, and shared-handle collection. Concurrency primitives are
implemented safely in the runtime on Rust `std` primitives (`std::thread`,
`Arc`, `Mutex`, `Condvar`, `std::task` wakeups); the core has no external
async-runtime dependency and requires no `unsafe` code.

**Execution model and isolates**

- An **isolate** is an independent interpreter state: private value heap,
  module top-level environments, cells, host values, collector state, root
  task, cooperative task executor, and FIFO ready queue. At most one OS thread
  executes an isolate at any time. Multiple isolates run in parallel on
  different threads with no global interpreter lock.
- Ordinary values never cross isolate boundaries by reference and no atomics
  are added to ordinary values. Values crossing a boundary are transferred by
  the rules below; channels and `Shared` host values are explicit shared
  handles.
- Immutable compiled program data (module code objects, prototypes, constant
  tables, diagnostics/source maps) is shared read-only across isolates of the
  same program. Each isolate has its own VM, frames, module binding storage,
  and heap.
- **Isolates are coarse-grained parallel workers, not lightweight actor
  processes.** The reference thread policy is: `std.isolate.spawn` lazily
  creates one dedicated OS thread for the new live isolate; the thread is
  joined and exits when the isolate's root task and owned descendants have
  drained. There is no global thread pool, background scheduler, or thread
  started at startup. Implementations may later reuse OS threads across
  completed isolates while preserving at-most-one-thread-per-isolate, startup,
  and observable semantics. Programs that need many concurrent waiting
  operations use tasks within one isolate; isolate count is expected to track
  CPU-bound parallel work, not request count. Embedders may intercept isolate
  creation to enforce resource limits or choose the OS thread policy (§10.6).
  If the OS thread cannot be created, `std.isolate.spawn` fails atomically
  with a catchable error of kind `"host"` and message
  `failed to create isolate thread`; no isolate is created and no task handle
  is returned or attached.
- Each isolate's executor drains only when its root task completes (including
  structured scope closing, §6.7). Host async completions and cross-thread
  wakeups use a thread-safe insertion queue into the owning isolate's ready
  queue; a waker never touches ordinary values or script frames. Stale or
  duplicate wakes are ignored.

**Channels (`std.channel`)**

- `channel([capacity]) -> channel` creates a new channel. The optional
  capacity must be a non-negative exact integer: omitted or `0` creates a
  **rendezvous** channel (a send completes only when matched by a receive);
  positive `n` creates a **bounded** channel holding at most `n` messages
  (send waits while the buffer is full). There are no unbounded channels;
  backpressure is explicit and bounded. Errors at construction:
  `channel() capacity must be a number, got TYPE` (kind `"type"`),
  `channel() capacity must be an integer` (kind `"type"`), and
  `channel() capacity must not be negative` (kind `"value"`).
- A channel is a shared handle: `type(ch) == "channel"`, truthy, Display/Repr
  `<channel>`, equality and hashing by handle identity, and `copy()` returns
  the same handle. Channel handles may be copied freely within an isolate and
  across isolate boundaries (including in transfer graphs and channel
  messages): every alias refers to the same thread-safe channel. Closing does
  not invalidate the handle; operations on a closed channel follow the rules
  below.
- Multiple tasks and isolates may send and receive on the same channel.
  Messages are delivered in FIFO order of committed sends; waiting senders and
  waiting receivers are queued FIFO and serviced in waiting order. Each send
  value is transferred by value according to the transfer rules below into an
  independent **isolate-neutral transfer snapshot** owned by the
  channel/operation; sender and receiver never share ordinary mutable state or
  cells through a channel. A receiver obtains an independent value in its own
  isolate's heap (or an equivalent value-semantics copy in the same isolate),
  so even a send and receive within one isolate copy cells in the message.
- **`ch.send(value)`** is an async method. Calling it performs ordinary
  method-call evaluation (arguments then receiver), validates arity/keyword
  rules, and returns a lazy task holding the receiver handle and argument;
  the send operation executes when the task starts. When executed:
  - if the task has an unmasked pending cancellation request, it raises the
    cancellation error before committing or enqueueing anything;
  - if capacity is available, or a receiver is waiting for a rendezvous, the
    send commits and the task completes with `none`; a waiting receiver
    becomes ready at the tail of its isolate's ready queue;
  - otherwise the task suspends in the channel's FIFO sender queue while
    holding its transferred snapshot; when a receive frees capacity or matches
    it, the send commits and the task resumes with `none`;
  - if the channel is closed before commit, the task completes with a
    catchable error of kind `"channel"` and message `send on closed channel`;
  - if cancellation is delivered before the send commits, its waiting entry
    is removed, the transferred snapshot is dropped, and no message is
    enqueued; if the send already committed, completion is success and
    cancellation is not retroactively applied. Persistent cancellation
    continues to apply at later cancellation points after the task resumes.
- **`ch.receive()`** is an async method. Calling it returns a lazy task; when
  executed it waits for a message or closure:
  - if the task has an unmasked pending cancellation request, it raises the
    cancellation error before consuming anything;
  - if a message is available (including a value from a waiting rendezvous
    sender or buffered message), it yields `[true, value]` and the receive
    task completes;
  - if the channel is closed and no buffered message remains, it yields
    `[false, none]`. Buffered messages are still delivered in FIFO order
    after `close()` before the closed-and-empty result;
  - if cancellation is delivered while waiting, the waiter is removed; no
    message is consumed or lost, and the task resumes with the cancellation
    error. Persistent cancellation continues to apply at later cancellation
    points after the task resumes.
- **`ch.close()`** is a synchronous mutating shared-handle method; it marks
  the channel closed so no further send can commit, wakes all waiting receivers
  with `[false, none]` if no buffered message can be delivered (after draining
  buffered messages in order), and wakes waiting senders with `send on closed
  channel`. Repeated `close()` is an idempotent no-op returning `none`.
  Channel methods follow the arity/keyword rules of §7.1; unknown methods
  yield `channel has no method 'NAME'`. Messages queued in a channel are
  bounded by its capacity and bounded waiting senders; dropping the last
  external handle and any pending operations, or channel-graph collection,
  drops queued messages and releases their values deterministically.
- **Multi-wait capability:** channel waiter registration is the runtime's
  atomic multi-endpoint wait primitive. A task can register interest in one
  or more channel endpoints in one atomic operation; the single-endpoint
  `send`/`receive` methods use that primitive through their lazy operation
  tasks. A future select/race/timeout combinator must be built on this
  registration primitive (not by spawning and racing separate send/receive
  tasks, because commit/cancel races could lose or reorder messages), must
  remove losing waiters without consuming messages, and must preserve
  deterministic FIFO waiter ordering (§14.2).

**Isolates (`std.isolate`)**

- `spawn(callable, args...) -> task` is a synchronous bundled function.
  `callable` must be a function value (user function, closure, builtin, or
  native function); otherwise it raises
  `std.isolate.spawn() first argument must be callable, got TYPE` (kind
  `"type"`). Extra arguments are transferred by value and passed positionally;
  keyword parameters of `callable` are not accepted by this native entry point
  (wrap a call with an ordinary function or closure to fix keywords).
- `std.isolate.spawn` validates and performs the whole transfer of callable,
  arguments, and the reachable module environments (see **Module environment
  transfer** below) **before** creating the isolate. If any value in the
  reachable copy is not transferable, or any included user module environment
  contains a non-transferable value (such as an open `Local` host handle),
  the call fails atomically with a catchable error (kind `"value"` or the
  failing host transfer's `HostError`) and no isolate is created.
- On success the child isolate is created and started immediately; the call
  returns an already-running `task` handle in the caller's isolate. That task
  is attached as an owned child of the caller's current task and follows all
  §6.7 scope, `await`, unobserved-error, cancellation, and shielding rules.
  Its result is the child root task's result, transferred back by value; its
  error is the child failure (or a transfer failure) as a catchable error
  value in the caller's isolate. `std.task.cancel` on the returned handle
  records persistent cancellation on the child isolate's root task and all
  its descendants; cancellation is cooperative across the isolate boundary,
  and child shielding masks delivery as specified in §6.7.
- The child isolate invokes `callable(args...)` in its root task. If the
  invocation returns a `task` value — whether `callable` is an async
  function/async arrow or a synchronous wrapper that returns a task — the
  child root awaits and adopts that task as its result (starting it as an
  owned child if unstarted). A normal return value is transferred as the
  result; an uncaught error becomes the task error. Task handles remain
  non-transferable as data (§ Value transfer); adoption happens inside the
  child isolate before the result transfer, so a returned task handle is
  never itself transferred back.
- **Child isolate initial state:** the child has a fresh heap and fresh native
  module instances. Immutable compiled program data is shared read-only. The
  included user module environments are copied by value from the spawning
  isolate using the module environment transfer rules below (module top-level
  statements are not re-executed); native module imports are rebound to the
  child's freshly initialized native module instances; cells in module
  bindings are copied as independent local cells; user function values,
  closure captures, and module globals are copied by value. The callable and
  arguments are then transferred, and the callable executes in the child root
  task.
- The child isolate runs its own executor and root task on its own OS thread;
  its tasks, channels, and host values are isolated according to these rules.
  It terminates after its root scope drains; the parent's task completion wakes
  the parent through the thread-safe ready queue. Stopping a child isolate
  always waits for its root task scope to drain; no isolate outlives its task
  owner.

**Module environment transfer**

The transfer graph for `std.isolate.spawn` consists of the callable, its
arguments, their reachable user function/closure values, and the user module
environments transitively required by those functions:

- **Reachable modules only.** Start with the callable and arguments. Whenever
  a user function or closure in the reachable graph is encountered, include
  its defining module's environment, and then recursively include every user
  module imported by an included module (the module import closure). Unrelated
  loaded modules are not copied, not inspected for transferability, and do not
  add cost or block spawning (a `Local` host value held only in an unrelated
  module does not fail the spawn).
- **Module environments copied by value.** For each included user module, its
  top-level environment is copied without re-executing top-level statements.
  Module globals (including cells and closures) follow the value transfer
  rules below with memoized identity across the whole spawn graph; included
  module namespace objects are fresh frozen namespace aliases over the
  child's copied environments, and identity/aliasing of exported values and
  function handles is preserved within the child.
- **Symbolic import/export rebinding.** Import bindings and module namespace
  references inside included module environments are not transferred as
  namespace values. They are rebuilt by module/export identity: a user-module
  import refers to the child's corresponding copied module environment and
  binding/export; imports of native modules or native function values are
  rebound to the child's freshly initialized native module instances and
  exports; builtins and immutable compiled code remain shared read-only.
  Module namespace values encountered explicitly as callable arguments,
  values, closure captures, or message data remain non-transferable
  (`cannot transfer module namespace across isolate boundary`).
- **Failure is atomic.** Any non-transferable value reachable through the
  callable, arguments, closure captures, or any value stored in an included
  module environment (including module globals that are `Local` host
  values, task handles, or namespace values used as data) aborts the whole
  spawn before any isolate is created or any top-level state runs.

**Value transfer across isolate and channel boundaries**

The same transfer semantics apply to `std.isolate.spawn`
callable/arguments/module environments/results/errors and to channel send
values, whether sender and receiver are in the same or different isolates.
Transfer is atomic and complete before the isolate starts or the send commits;
failure leaves no partial isolate or queued message.

- **Transfer snapshots.** Every transfer builds an isolate-neutral owned
  **transfer snapshot**. Snapshot nodes contain no local `Rc`/`RefCell`
  heap references and no local host handles; identity and cycles inside one
  snapshot (through copied cells or capturing closures) are represented by
  snapshot-local node indices, so the snapshot is acyclic as an owned Rust
  value and drops deterministically. Channel handles and `Shared` host
  handles inside a snapshot are strong thread-safe shared-handle references.
  Materializing a snapshot in the destination isolate reconstructs an
  independent local heap graph (fresh cells, preserved cycles and internal
  identity), converts shared handles into additional destination aliases, and
  atomically installs the result; the snapshot is then dropped. Channel
  messages in queues or waiting sender entries are snapshots; isolate results
  and errors cross back as snapshots as well.
- **Ordinary values** — `none`, bool, number, string, bytes, list, map,
  record, enum, error — are copied by value into the destination isolate's
  heap. Copy-on-write data keeps its value semantics; no reference-counted
  handle for ordinary values is shared between heaps. Structural equality and
  content identity remain unchanged.
- **Cells** — a `cell` is copied as a fresh, independent cell in the
  destination isolate. Internal identity is preserved within one transferred
  graph: if the same source cell is reachable through multiple paths, all
  corresponding destination paths refer to the same new cell; cycles through
  cells are preserved as cycles within the destination heap and are handled by
  that isolate's scoped collector. The source cell is never aliased by the
  destination. A snapshot that is never materialized simply drops its
  snapshot-local nodes without leaking cycles.
- **Functions and closures** — function values are transferred as code identity
  in the shared program plus copied closure captures using these rules. Named
  module functions resolve through the destination's copied module environment
  obtained by Module environment transfer; builtins and native module
  functions are rebound to the destination isolate's equivalents by
  module/export identity, preserving internal aliasing. A closure whose
  captures include non-transferable host values or task/module-namespace
  handles fails the transfer atomically.
- **Channels** — channel handles transfer as **shared handles**: the
  destination receives another handle to the same thread-safe channel, not a
  copy of its queue. Channels may appear in arguments, results, module
  environments, and messages. A channel handle stored in a transfer snapshot
  is an internal strong edge in the global channel graph; a channel handle
  materialized into an isolate heap (or otherwise held by an isolate) is an
  external reference (§ Collector and leak-freedom integration).
- **Tasks and module namespaces** — `task` handles are isolate-local and are
  **not transferable**: encountering one raises a catchable error of kind
  `"value"` with message `cannot transfer task across isolate boundary`.
  Module namespace values used as data are likewise not transferable:
  `cannot transfer module namespace across isolate boundary`. (This does not
  prevent functions from resolving their defining module through the
  destination's copied module environment or import wiring from being rebuilt
  symbolically by Module environment transfer.)
- **Host values** — obey the descriptor's transfer policy (§10.6):
  - `Local` (default): rejected with `cannot transfer host value across
    isolate boundary` (kind `"value"`);
  - `Transfer`: the host's transfer function produces an independent local
    handle in the destination isolate; a host error aborts transfer with that
    `HostError`'s kind and message;
  - `Shared`: the destination receives another handle to the same thread-safe
    shared resource; resource identity/equality follows the type's declared
    equality policy, and the shared handle is an external/opaque leaf that never
    creates outgoing script-value edges. Callbacks stored by shared host
    values remain bound to their originating isolate and fail with `"host"`
    if invoked from another isolate (§10.6).
- **Errors** — error values copy by value (`kind` and `message`); source-line
  metadata is not part of an error value (§3.2). An error crossing an isolate
  boundary is a normal error value in the destination and can be caught or
  re-thrown.

**Collector and leak-freedom integration**

- **Isolate-local cycles.** The scoped collector of §10.5 runs per isolate and
  treats live and suspended task frames, registers, task results/errors,
  awaiter lists, cells, and isolate-local heap values as roots/traversable
  nodes. A cycle wholly inside one isolate passes through a local `cell` or
  `task` shared handle (or both). Channel handles held by an isolate are
  opaque shared nodes to this collector and count as external references to
  the channel graph; when a local cycle holding a channel handle is swept, the
  external reference is released. Owned children prune completed results/frames
  and observed error bookkeeping as specified in §6.7, so a long-lived owner
  does not retain completed child state.
- **Cross-isolate cycles.** Tasks are isolate-local, cells are copied at every
  isolate/channel boundary, local host values are rejected, and shared host
  values are opaque leaves with no strong script-value edges (their script
  callbacks are weak and scope-bound). Therefore any cycle spanning isolates
  can only pass through shared **channels**: a channel queue or waiting-sender
  snapshot contains a transfer graph that may hold channel handles, and those
  channel handles reference other channels. Transfer snapshots themselves are
  acyclic owned arena/index graphs, so snapshot-local copied cells and closures
  cannot leak independently.
- **Channel-graph collector.** Shared channels form a thread-safe global graph.
  Each channel maintains an external reference count (handles held by isolate
  heaps/frames/registers and in-progress roots) and internal edges (channel
  handles stored inside queued or waiting transfer snapshots). A dedicated
  channel-graph collector marks all channels reachable from channels with a
  positive external reference count, following channel references through
  queued and waiting snapshots (including channel handles nested in copied
  cells, closures, containers, or records inside those snapshots). It then
  sweeps unmarked channels: their queued/waiting snapshots are dropped
  deterministically, releasing values and decrementing internal channel
  references, cascading through the unreachable cycle and removing the
  channels from the live registry. Creating a message snapshot adds internal
  edges/references for its channel handles; materializing a snapshot converts
  its channel handles to external references in the destination isolate.
  A waiting task always holds an external handle to the channel it waits on,
  so a channel with a live waiter is marked and never swept. Collection
  synchronizes with channel operations using the channels' locks in a fixed
  order and never races a mutating operation on a channel being swept; closed
  channels with buffered messages remain alive while externally referenced.
- **Safepoints and reclamation.** Isolate-local collection safepoints include
  statement boundaries, await suspension and resumption, task completion, and
  host-operation returns. Channel-graph collection runs at channel
  close/last-external-reference release and at isolate collection safepoints;
  it only observes thread-safe channel state and never traces isolate-local
  plain values. Active task frames and active operations are roots and are
  never collected; completed task results/errors and queued channel values
  are released when their owning handles and roots become unreachable, or when
  the channel-graph collector sweeps an unreachable channel cycle. Ordinary
  values still carry no GC headers, and scripts that create no cell, task, or
  channel never initialize either collector.
- Cancelled tasks unwind deterministically (including shielded cleanup where
  requested), dropping their frame values and cancelling unshielded host
  operations as specified in §6.7; completed/cancelled task state and dropped
  channel queues release their values without leaks. Long-running tests cover
  repeated task/channel/isolate lifecycles, cancellation and shielding paths,
  module-transfer isolation, and isolate-local and cross-isolate channel cycle
  collection (§13.5).

### 10.8 Dynamic native plugins

Native modules may also be delivered as separately compiled shared libraries
(`.dll`, `.so`, or `.dylib`) loaded on demand. A dynamically loaded plugin
implements the same host contract as compiled-in native modules (§10.6: host
values, synchronous and asynchronous callables, `Arity` metadata, error and
`HostContext` rules, frozen exports, and per-interpreter identity) across a
stable, versioned C ABI boundary. The boundary is wrapped by a safe Rust SDK
for plugin authors.

**Enabled by policy, not by the script.**

- The official CLI enables dynamic plugin loading by default for commands that
  execute scripts (`run`, `repl`, and `test`) and accepts `--no-plugins` to
  disable it for an invocation (§12.1). When disabled, no plugin search
  directory is consulted and no plugin library is loaded; imports that only a
  plugin could satisfy fail as module-not-found.
- An embedded host disables dynamic plugin loading by default. An embedder
  opting in supplies an ordered list of search directories through the
  interpreter configuration (§10.6). There are no implicit search directories
  for an embedded interpreter.
- There is no script-level loader API: a plugin is imported with the ordinary
  `import`/`from` syntax (§9.1). Plugins are trusted native code with the same
  trust as the host process; dynamic loading is not a sandbox.

**Resolution and naming.**

- Dynamic plugins are considered only for a non-`std` module name that is a
  single identifier with no dots. Dotted names never probe for plugins.
- Resolution order for such a name is: (1) the native module registry
  (bundled `std.*` modules and embedder-registered modules, §10.2), (2) the
  project source mapping `<project-root>/<name>.lv` (§9.2), and (3) the enabled
  plugin search directories in order. Registered modules and project source
  files are never shadowed by a plugin library.
- Each search directory is probed for exactly one platform file name for the
  module name, matching Cargo's default `cdylib` output: `<name>.dll` on
  Windows, `lib<name>.so` on Linux/Unix systems, and `lib<name>.dylib` on
  macOS. No alternative extensions or prefixes are probed. The first matching
  directory wins.
- The official CLI's search directory list contains exactly
  `<project-root>/src/`. It is resolved relative to the project root, never the
  current working directory, and there is no environment-variable search path.
  An embedder's search directories are used as supplied in order.
- A module name with no matching source file or library is the ordinary
  module-not-found load-time error (§11.5).
- A plugin's module name and every export name follow §10.6: the module name
  is a single valid identifier (`std` is reserved), export names must be valid
  identifiers, export names beginning with `_` are private (§9.3), exports
  must be unique, and invalid descriptor or export metadata is a load-time
  error.

**Loading, initialization, and lifecycle.**

- Plugins are located and loaded lazily during the static loading phase of
  §9.5, only for modules actually imported. A program with no imports performs
  no plugin search-directory probes and loads no plugin libraries; scripts
  without plugins pay no startup cost and allocate no plugin state (§13.3).
- During graph resolution the loader opens the library and validates its ABI
  version and shape, module descriptor, and export metadata before any module
  body runs. Library-open, ABI-mismatch, or descriptor-validation failures are
  load-time errors, like a missing or unreadable source file, and abort loading
  before any user code executes.
- A plugin module is materialized once per interpreter by the same rules as a
  native module (§10.6): its init hook (if any) runs before the importing
  module's body, initializes exports that are frozen into a read-only namespace,
  creates one function value per export per interpreter, and reports
  initialization failure as a load-time error. Isolate children receive fresh
  per-isolate instances under the same interpreter configuration; a plugin
  module holds no hidden global state and carries per-interpreter state only
  through host values, `std.cell` handles, or state owned by its exported
  function values.
- A loaded plugin library is never unloaded while any host value, callback,
  exported function value, task, or interpreter that can refer to it remains
  alive; the loader may keep libraries resident for the process lifetime.
  Callbacks and host values owned by plugin code therefore remain valid for as
  long as the §10.4 ownership rules permit them to exist.
- **ABI boundary.** The plugin boundary is a versioned C ABI with a host API
  function table passed to the plugin at load time (function pointers plus ABI
  version and table-size metadata), one fixed plugin entry point exporting the
  module descriptor and exports, and explicit compatibility checks in both
  directions (§1.3). The exact `repr(C)` layouts, symbol names, status codes,
  table entries, and version constants live in a separate versioned interface
  reference (`levitas-abi` crate documentation and generated C header), not in
  this document. `unsafe` code for library loading, ABI marshalling, and entry
  glue is confined to an audited boundary (§1.3); the authoring SDK exposes
  safe Rust wrappers over the same native-module concepts as §10.6.
- The ABI preserves §10.6 semantics across the boundary: conversions are
  explicit and checked on both sides, handle use is validated, arity is
  declared and enforced, errors carry their kind and message as catchable
  errors, and panics never unwind across the boundary (they are caught and
  converted to `"host"` errors). Plugin code remains compiled native code;
  dynamic loading adds boundary conversion overhead per call, not interpreted
  execution.
- Static inspection never loads plugin libraries. `lint` and `fmt` do not open
  plugin libraries; an import that resolves to a plugin is opaque to `lint`'s
  export-name validation because exports are known only by loading the library.

---

## 11. Errors and Diagnostics

> **Reference detail (non-contractual wording).** This section specifies error
> formats and lists reference diagnostics. Error formats, source positions, exit
> codes, and the fact that each condition is an error are part of the contract;
> exact message wording may be improved without a spec change (§15.2).

### 11.1 Error formats

- **Lex error display:** `line:col: msg` (`LexError::fmt`).
- **Parse error display:** `line:col: msg` (`ParseError::fmt`).
- **Runtime error display:** `line N: msg` if `line > 0`, else `msg`
  (`RuntimeError::fmt`).
- **File wrapper output:**
  - read failure: `Error: cannot read 'PATH': ...`
  - lex/parse: `PATH: line:col: msg`
  - runtime: `Error: line N: msg` (or `Error: msg` for line 0)
- **REPL errors:** `Error: MESSAGE` on stderr.
- All runtime expression errors carry the expression/statement line where
  raised.

### 11.2 Lexical errors

- `unexpected character 'CH' (use 'not' for negation, '!=' still works)` for lone `!`
- `unexpected character 'CH'` for any other unknown char (`&`, `|`, `^`, `~`,
  `<<`, and `>>` are valid bitwise operators, §2.7)
- `unknown escape sequence '\X'`
- `unterminated string (newline in string)`
- `unterminated string` (EOF; `is_eof = true`)
- `unterminated bytes literal (newline in bytes literal)`
- `unterminated bytes literal` (EOF; `is_eof = true`)
- `non-ASCII character in bytes literal (use \xNN escapes)`
- `control character in bytes literal (use an escape)`
- `invalid hex escape in bytes literal (expected two hex digits)`
- `unterminated formatted string (newline in formatted string)`
- `unterminated formatted string` (EOF; `is_eof = true`)
- `unterminated block comment` (EOF; `is_eof = true`, reported at opening position)

### 11.3 Parse errors

- `expected '{', found ...` / `expected '}', found ...` / `expected '(', found ...`
  / `expected ')', found ...` / `expected ']', found ...` / `expected ':', found ...`
  / `expected 'in', found ...` / `expected '=>', found ...`
- `expected end of input, found ...` (extra tokens after a complete program
  context — e.g. unmatched closing brace at top level causes block parsing to
  stop at EOF? Top-level parse expects Eof, so a stray `}` yields
  `expected end of input, found ...`).
- `expected function name after 'function', found ...` (only in fn-def path;
  in practice the statement-level check distinguishes by lookahead)
- `expected parameter name, found ...`
- `expected field name, found ...`
- `duplicate field 'NAME' in record NAME`
- `record declarations are only allowed at the top level`
- `duplicate variant 'NAME' in enum ENUM`
- `duplicate field 'NAME' in variant ENUM.VARIANT`
- `enum declarations are only allowed at the top level`
- `enum declaration must declare at least one variant`
- `expected variant name, found ...`
- `expected pattern, found ...`
- `duplicate binding 'NAME' in pattern`
- `duplicate field 'NAME' in pattern`
- `match requires at least one arm`
- `empty interpolation in formatted string`
- `unmatched '}' in formatted string (use '}}' for a literal brace)`
- `unterminated interpolation in formatted string`
- `duplicate parameter 'NAME'`
- `required parameter 'NAME' cannot follow parameter 'PREV' with a default value`
- `expected 'function' or a lambda after 'async', found ...`
- `'await' is only allowed inside an async function or at the top level`
- `'await' is not allowed in parameter default expressions`
- `duplicate keyword argument 'NAME'`
- `positional argument follows keyword argument`
- `expected loop variable after 'for', found ...`
- `invalid loop pattern (expected a name or [names])`
- `invalid assignment target` (target not Var/Index/Get, or list literal with
  non-`=` operator, or list literal containing non-pattern items; parse error
  line = assignment operator line, col 1 in error object)
- `expected name after '.', found ...`
- `expected expression, found ...`
- Parse errors are flagged `is_eof` when the offending/found token is `Eof`.

### 11.4 Runtime error catalogue

**Variables / calls / flow**

- `undefined variable 'NAME'`
- `cannot call value of type TYPE (SHORT)`
- `function 'NAME' expects at most N argument(s), got M` (too many positional arguments; N is the declared parameter count)
- `function 'NAME' missing required argument(s): 'a', 'b'` (kind `"arity"`)
- `function 'NAME' got an unexpected keyword argument 'K'` (kind `"arity"`)
- `function 'NAME' got multiple values for argument 'K'` (kind `"arity"`)
- `NAME() does not accept keyword arguments` (kind `"arity"`; built-in functions and built-in/host methods)
- `native function MODULE.NAME() does not accept keyword arguments` (kind `"arity"`; native module functions)
- `cannot call value of type ...` (builtin unknown builtin internal:
  `unknown builtin 'NAME'` — unreachable via normal lookup)
- `'return' outside a function`
- `'break' outside a loop`
- `'continue' outside a loop`
- `invalid assignment target`
- `invalid destructuring pattern`
- `cannot destructure REPR (type TYPE) as a list`
- `cannot destructure list of length N into M names`

**Operators / indexing / slicing**

- `operand of '-' must be a number, got TYPE`
- `cannot add TYPE and TYPE`
- `cannot multiply TYPE and TYPE`
- `left operand must be a number, got TYPE` / `right operand must be a number, got TYPE`
  (for `-`, `/`, `%`, `**`)
- `division by zero`
- `division by zero (in '%')`
- `cannot compare NaN`
- `cannot compare TYPE and TYPE`
- `cannot repeat REPR (type TYPE)` (internal unreachable via `*`, which
  pre-checks types)
- `repeat count must be an integer`
- `repeat count must be a number, got TYPE`
- `repeat count is too large`
- `left side of 'in' for a string must be a string, got TYPE`
- `right side of 'in' must be a list, map, string or bytes, got TYPE`
- `index must be an integer` / `index must be a number, got TYPE`
- `index out of bounds: I (length LEN)`
- `key not found: REPR`
- `key not found: "NAME"` (attribute access on map)
- `TYPE has no attribute 'NAME' (methods must be called)`
- `cannot index REPR (type TYPE)`
- `cannot slice REPR (type TYPE)`
- `slice step must be an integer` / `slice step must be a number, got TYPE`
- `slice index must be an integer` / `slice index must be a number, got TYPE`
- `slice step cannot be zero`

**Iteration**

- `cannot iterate over TYPE`

**Mutation / places**

- `invalid assignment target`
- `undefined variable 'NAME'` (root missing, including unbound builtin place)
- `cannot mutate through a string index (strings are immutable)`
- `cannot mutate through a bytes index (bytes elements are numbers)`
- `cannot index REPR (type TYPE)`
- `key not found: REPR` (missing intermediate map key)
- `key not found: "NAME"` (missing intermediate attribute key)
- `cannot access '.NAME' on TYPE`
- `index out of bounds` (intermediate descent)
- `index out of bounds: I (length LEN)` (final list/bytes assignment)
- `strings are immutable: cannot assign to a string index`
- `cannot assign index on REPR (type TYPE)`
- `cannot assign '.NAME' on TYPE`

**Records**

- `cannot construct record from REPR (type TYPE)` (record literal head is not a record type value)
- `missing field 'FIELD' for record NAME`
- `duplicate field 'FIELD' in record NAME`
- `record NAME has no field 'FIELD'` (read, place path, final assignment, or unknown literal field)
- `NAME has no method 'M'` (record value; `NAME` is the declared record name, e.g. `Point has no method 'foo'`) and `type has no method 'M'` (record type value; only `copy()` exists, §7.1)

**Enums and match**

- `record type NAME has no variants` (construction-literal prefix is a record type value)
- `enum type NAME requires a variant name (write NAME.Variant { ... })` (brace literal head is an enum type value)
- `enum NAME has no variant 'V'` (construction, attribute read, or pattern head)
- `missing field 'FIELD' for variant NAME.V`
- `variant NAME.V has no field 'FIELD'` (construction or pattern)
- `duplicate field 'FIELD' in variant NAME.V` (construction)
- `variant NAME.V has fields; construct it with NAME.V { ... }` (payload variant read without braces)
- `variant pattern requires an enum type value, got REPR (type TYPE)` (pattern head prefix is not an enum type value)
- `cannot access '.FIELD' on enum NAME (match the value to extract its fields)` (attribute read or intermediate place path)
- `cannot assign '.FIELD' on NAME (enum values are immutable; construct a new value)` (final place assignment)
- `no match for value REPR` (kind `"value"`; no arm matched the scrutinee)
- `NAME has no method 'M'` (enum value; `NAME` is the declared enum name) and `type has no method 'M'` (enum type value; only `copy()` exists, §7.1)

**Bytes**

- `cannot convert TYPE to bytes` (`bytes()` builtin)
- `byte must be an integer` / `byte must be a number, got TYPE` / `byte value must be in 0..255` (byte rule, §4.12 — index assignment, `bytes(list)` elements, `append`/`push`, and integer operands of `in`/`contains`/`find`)
- `invalid UTF-8 at byte N` (kind `"value"`; `decode()`, `N` is the 0-based byte offset)
- `left side of 'in' for bytes must be a byte integer or bytes, got TYPE`
- `contains() argument must be a byte integer or bytes, got TYPE`
- `find() argument must be a byte integer or bytes, got TYPE`
- `extend() expects bytes, got TYPE`
- `pop from empty bytes`
- `cannot mutate through a bytes index (bytes elements are numbers)` (intermediate place target)
- `bytes has no method 'NAME'`

**Methods**

- `TYPE has no method 'NAME'` (non-container receiver, or function/bool/number/none)
- `list has no method 'NAME'` / `map has no method 'NAME'` / `string has no method 'NAME'` / `bytes has no method 'NAME'` / `task has no method 'NAME'` / `channel has no method 'NAME'`
- `NAME() expects ARITY argument(s), got N`
- sort-specific:
  - `sort() must be called on a list, got TYPE`
  - `sort() keys must be all numbers, all strings, or all bytes`
- list-specific:
  - `extend() expects a list, got TYPE`
  - `pop from empty list`
  - `remove: value not in list: REPR`
  - `index: value not in list: REPR`
  - `insert index must be an integer` / `insert index must be a number, got TYPE`
- map-specific:
  - `key not found: REPR` (pop/remove without default)
- string-specific:
  - `split() separator must be a string, got TYPE`
  - `split() separator must not be empty`
  - `join() expects a list, got TYPE`
  - `replace() first argument must be a string, got TYPE`
  - `replace() second argument must be a string, got TYPE`
  - `contains() argument must be a string, got TYPE`
  - `starts_with() argument must be a string, got TYPE`
  - `ends_with() argument must be a string, got TYPE`
  - `find() argument must be a string, got TYPE`

**Concurrency**

- `await expects a task, got TYPE` (kind `"type"`)
- `task cannot await itself` (kind `"task"`)
- `std.task.spawn() argument must be a task, got TYPE` (kind `"type"`)
- `std.task.cancel() argument must be a task, got TYPE` (kind `"type"`)
- `std.task.scope() first argument must be callable, got TYPE` (kind `"type"`)
- `std.task.shield() first argument must be callable, got TYPE` (kind `"type"`)
- `task has already started` (kind `"task"`; spawning a running task)
- `task has already completed` (kind `"task"`; spawning a completed/unstarted-cancelled task)
- `task cancelled` (kind `"cancelled"`; persistent cooperative cancellation error, §6.7)
- `std.isolate.spawn() first argument must be callable, got TYPE` (kind `"type"`)
- `failed to create isolate thread` (kind `"host"`; OS thread creation failed during isolate spawn)
- `cannot transfer task across isolate boundary` (kind `"value"`)
- `cannot transfer module namespace across isolate boundary` (kind `"value"`)
- `cannot transfer host value across isolate boundary` (kind `"value"`)
- `channel() capacity must be a number, got TYPE` (kind `"type"`)
- `channel() capacity must be an integer` (kind `"type"`)
- `channel() capacity must not be negative` (kind `"value"`)
- `send on closed channel` (kind `"channel"`)

**Builtins**

- `length() of REPR (type TYPE)`
- `cannot convert TYPE to integer` / `invalid integer: "TEXT"`
- `cannot convert TYPE to float` / `invalid float: "TEXT"`
- `abs() argument must be a number, got TYPE`
- `min() expects at least 1 argument, got 0` / `max() expects at least 1 argument, got 0`
- `cannot compare ...` from min/max
- `enumerate() expects a list, string, map or bytes, got TYPE`
- `range() argument must be an integer` / `range() argument must be a number, got TYPE`
- `range() step must not be zero`
- `range() is too large`
- `input() failed: OS_ERROR`
- `exit() argument must be an integer` / `exit() argument must be a number, got TYPE`
- `NAME() expects ARITY argument(s), got N` for all fixed-arity builtins

**Number, map-key, binding, and module errors:**

- `integer overflow` (checked integer arithmetic, unary `-` of `i64::MIN`,
  `abs(i64::MIN)`, checked exponentiation, and `std.math.idiv`/`divmod` of
  `i64::MIN` by `-1`; `/` itself always produces a float)
- `shift count out of range` (shift count not in `0..63`)
- `bitwise operand must be a number, got TYPE` / `bitwise operand must be an
  integer`
- `cannot use NaN as a map key` (keys that are or contain NaN, §4.8)
- `local variable 'NAME' is used before assignment` (§6.4)
- `cannot mutate captured binding 'NAME' (captured by value; use a cell)`
  (§6.4, §7.1)
- `can only throw an error or string` (§3.2, §6.2)
- module/import read-only errors in §11.5

**Additional lex/parse errors:**

- `integer literal out of range` (§2.5)
- non-associative comparison parse errors: a second comparison, equality, or
  `in` operator without parentheses (`a < b < c`, `a == b == c`,
  `a < b == c`, `x in ys in zs`, §3.3)

---

### 11.5 Module error messages

Error conditions below are normative for the module system (§9); the exact
wording is reference text and, like all diagnostic wording, is non-contractual
(§15.2).

**Parse/static-position errors** (reported `PATH: line:col: message`):

- import declaration inside a function/block/expression:
  `'import' is only allowed at the top level` (or equivalent wording for
  `from ... import`);
- malformed dotted name/alias/import item: standard parse error
  (`expected ... , found ...`).

**Graph/load-time errors** (reported before any module body executes, exit
code 1 in file mode):

- `module 'a.b' not found (expected PATH)`
- `cannot read module 'a.b' (PATH): OS_ERROR`
- `cannot load native module 'foo' (PATH): OS_ERROR` (dynamic plugin open
  failure)
- `native module 'foo' has incompatible ABI (plugin ABI X, host ABI Y)`
- `native module 'foo' has invalid export name 'bar'` (or duplicate-export
  diagnostic `duplicate export 'bar' in native module 'foo'`)
- `circular import: a -> b -> a`
- `duplicate import binding 'x'`
- `cannot bind import name 'x': already defined in this module`

Dynamic plugin load/ABI/descriptor errors are detected while resolving the
module graph (§9.5 step 2, §10.8) before any module body runs.

**Import-resolution errors during initialization** (detected in §9.5 step 4
after the dependency's exports are frozen and before the importing module's
body runs; exit code 1 in file mode; the dependency has already initialized
and is not rolled back):

- `module 'a.b' has no exported name 'x'`
- `name 'x' in module 'a.b' is private`

**Runtime / top-level binding errors:**

- `cannot assign to imported binding 'x'` (bare, compound, or destructuring
  assignment at module top level)
- `cannot mutate imported binding 'x' (read-only)` (place assignment or a
  mutating method of a copy-on-write container through a `from`-imported
  binding; shared-handle `cell`/host mutation remains allowed, §7.1)
- `module 'a.b' is read-only: cannot assign '.x'` (simple and compound
  attribute assignment on a namespace)
- `module 'a.b' is read-only: cannot mutate '.x'` (place-chained assignment
  or a mutating method of a copy-on-write container through an exported
  container, e.g. `ns.items.append(1)`; shared-handle calls such as
  `ns.c.set(v)` on an exported cell or mutating host methods are allowed,
  §9.4)
- ordinary type errors mention `module` where a namespace is used as an
  unsupported operand/receiver (`cannot index <module a.b> (type module)`,
  `cannot iterate over module`, `module has no method 'name'`, etc.).

---

## 12. CLI and Tooling

The `lv` binary is the single entry point for running scripts, the REPL,
linting, testing, and formatting. All subcommands share the same lexer, parser,
resolver, and diagnostics engine, and tooling adds zero startup cost to normal
script execution (§12.7). The 0.1.0 reference implementation provides the runner
and REPL plus initial `lint`, `test`, and `fmt` subcommands with a small
rule/format subset (§14.4); the full tooling interface below is the specified
design.

### 12.1 Command model

Invocation forms:

```
lv                                     start the REPL
lv [--no-plugins] <file.lv> [args...]  run a program (0.1.0-compatible shorthand)
lv run [--root DIR] [--no-plugins] [--] <file.lv> [args...]
lv repl [--root DIR] [--no-plugins]
lv lint [--root DIR] [paths...]
lv test [--root DIR] [--no-plugins] [paths...] [--filter PATTERN]
lv fmt [--root DIR] [--check] [paths...]
lv --help | -h                         print help
lv help                                same as --help
lv --version | -V                      print lv VERSION
lv version                             same as --version
```

- A first argument matching one of the reserved subcommands (`run`, `repl`,
  `lint`, `test`, `fmt`, `help`, `version`) selects that command. A
  source file whose name collides with a subcommand is run explicitly with
  `lv run ./lint` (or any path containing a separator).
- `--no-plugins` disables dynamic native plugin loading for that invocation.
  It is accepted by `run`, `repl`, `test`, and the `lv <file.lv>` shorthand
  (before the source file path); when given, no plugin search directory is
  consulted and no plugin library is loaded (§10.8). Without it, those commands
  have dynamic plugin loading enabled by default and search only
  `<project-root>/src/`. `lint` and `fmt` never load plugins.
- `lv` with no arguments starts the REPL. `lv <file.lv> [args...]`
  is shorthand for `run` and remains compatible with 0.1.0.
- `--help` / `-h` and `help` print help and exit 0; `--version` / `-V` and
  `version` print `lv VERSION` (for this release, `lv 0.1.0`) and
  exit 0. Any of these combined with extra arguments prints the usage line to
  stderr and exits 2. Help lists the invocation forms; its exact wording is
  non-contractual.
- `--root <dir>` overrides the project root for that invocation (§9.2).
  Without it, tool commands (`lint`, `test`, `fmt`) use the nearest
  ancestor `levitas.toml` from the current working directory, falling back to
  the current working directory. `run` and `repl` resolve the project root as
  specified in §9.2 (manifest search is lazy and only runs for files that
  contain top-level `import`/`from` declarations).
- `--` ends option parsing before the source file path, allowing files whose
  names start with `-`.
- `paths...` accepts files and directories resolved from the current working
  directory; directories are scanned recursively for `*.lv`, skipping hidden
  directories and `target/`. When no path is given, `lint` and `fmt`
  scan the project root, and `test` scans `<project-root>/tests/` if that
  directory exists, otherwise the project root.
- Diagnostics are printed to stderr as `PATH:LINE:COL: MESSAGE` (with an
  optional severity prefix). Exit codes are: `0` clean; `1` errors (including
  definite lint errors), lint warnings under `--deny-warnings`, or failing
  tests; `2` usage/internal error.
  Machine-readable output and stable diagnostic identifiers are extensions of
  this interface.
- *0.1.0 reference detail:* the current binary implements the invocation forms
  above, including `run`, `repl`, `lint`, `test`, `fmt`, `help`,
  `version`, and `--root`; the tool subcommands provide the initial subsets
  listed in §14.4, and arguments after the script path become `args()`.
  Dynamic native plugin loading and `--no-plugins` (§10.8) are specified but
  not yet implemented in 0.1.0 (§14.4).

### 12.2 Running files

1. Reads the file as UTF-8 text. Read failure (missing file, invalid UTF-8,
   permission): prints `Error: cannot read 'PATH': OS_ERROR` to stderr, exit
   code 1.
2. Lexes and parses. Lex/parse error: prints `PATH: line:col: MESSAGE` to
   stderr, exit code 1.
3. Creates a fresh interpreter (root module) with dynamic native plugin
   loading enabled by default unless `--no-plugins` was given (§10.8), sets
   script arguments from the arguments after the file path (`args()`), and
   executes the program in the project root environment (§9.2). Success exit
   code is 0. Expression statement results are discarded (nothing prints
   except via `print`).
   Uncaught runtime error: prints `Error: MESSAGE` to stderr (runtime message
   includes `line N: ` when line > 0), exit code 1. `exit(code)` terminates
   immediately with `code` and is not catchable.

### 12.3 REPL

Started by `lv` with no arguments or by `lv repl`.

- Runs inside one persistent root module whose project root is the process's
  current working directory at startup unless `--root` is given (§9.7).
  Globals and function definitions persist across inputs.
- Prints banner `lv <version> - type 'exit' to quit, multi-line blocks are
  joined automatically` (for 0.1.0:
  `lv 0.1.0 - type 'exit' to quit, multi-line blocks are joined automatically`).
- Prompts `lv> `; continuation prompt is `... `.
- Reads lines from stdin. EOF exits with code 0 after printing a newline.
- Empty/whitespace-only buffered input is cleared and re-prompted. A line whose
  trimmed buffer is exactly `exit` or `quit` exits with code 0 (checked before
  parsing; case-sensitive).
- The accumulated buffer is parsed as a program:
  - **Incomplete input** (unclosed brace/paren/bracket, trailing continuation
    token expecting an operand, unterminated string or block comment at EOF)
    keeps the buffer and switches to `... ` so the next line is appended.
  - **Complete valid program:** clears the buffer, executes the statements
    against the persistent interpreter. The trailing expression statement's
    value is displayed with `repr()` when it is not `none`; any non-expression
    statement resets the trailing result to `none`. Top-level strings therefore
    appear quoted.
  - **Lex/parse error:** clears the buffer and prints `Error: MESSAGE` to
    stderr; the REPL continues.
  - **Runtime error:** prints `Error: MESSAGE` to stderr; the REPL continues.
    Top-level `return`/`break`/`continue` outside their valid contexts are
    reported the same way.
- Imports entered at the REPL follow the static rules of §9.7 (loaded modules
  are cached for the session and not hot-reloaded).

### 12.4 `lint` — static analysis, style and quality warnings

- Lints without executing code: it lexes, parses, resolves imports and names,
  and reports **definite** errors before the program runs. Nothing with side
  effects is evaluated, and dynamic plugin libraries are never loaded: an
  import that resolves to a plugin is opaque to export-name validation
  (§10.8).
- Definite errors include syntax errors, misplaced `return`/`break`/`continue`,
  undefined variable references where resolution is definite, reads of
  uninitialized function-wide locals, invalid assignment targets, place or
  mutating-method writes to captured/imported/read-only bindings, unresolvable
  or circular imports, import-name conflicts under §9, and variant pattern
  heads that statically resolve to an unknown enum variant or field. Definite
  errors fail the lint run (exit code `1`).
- Respects dynamic language semantics: because functions can refer to module
  globals and dynamically dispatched values, it reports only diagnostics that
  are certain to fail; it never rejects a program that would run.
- **Match analysis (advisory):** when the scrutinee's possible shapes are
  statically known (for example a freshly constructed enum variant, a boolean
  expression, or `none`), `lint` warns about non-exhaustive matches, naming
  the missing variants or values (guarded arms never count as coverage), and
  about arms that can never be reached (for example arms after an unguarded
  binding or `_`, or arms naming a variant a known scrutinee cannot have).
  These warnings carry stable diagnostic codes, print with a severity
  prefix, and do not change the exit code. A match that is statically certain
  to fail (a known scrutinee no arm can match, with no wildcard or binding
  arm) is a definite error. Runtime failure remains governed by §6.6.
- Builds the same static resolver and slot information the bytecode VM uses
  (§13.4), so lint and runtime agree on names and captures; parameter default
  expressions are included in function-wide local analysis and free-variable
  capture sets (§6.3, §6.4).
- Style and quality rules are warnings by default and do not change the exit
  code; `--deny-warnings` makes them exit `1`. They flag likely mistakes and
  style drift, for example unused bindings, shadowed builtins, suspicious
  float equality, or redundant conditions. Each rule has a stable identifier
  so message wording can evolve; rules can be enabled, disabled, or configured
  in `levitas.toml` (for example under a `[lint]` table).
- Lint rules must not contradict the language's deliberate semantics (§1.4).

### 12.5 `test` — built-in test runner

- Discovers test files by convention (`*_test.lv`; default
  `<project-root>/tests/` when it exists, otherwise the project root or the
  explicit paths given), each run in an isolated module environment under §9 so
  top-level state does not leak between test files. Imports resolve from the
  project root (§9.2), so `tests/math_test.lv` can `import utils.math`.
- Tests are registered through `std.test` (§10.5):
  `from std.test import test, assert, assert_eq`; a test is
  `test("name", function() { ... })` (or an expression-bodied lambda such as
  `test("name", () => assert_eq(1 + 1, 2))`). Assertion failures and uncaught
  runtime errors inside a test fail that test; each test reports pass/fail,
  source location, and expected vs actual values on failure.
- Output is deterministic, with a summary of passed, failed, and skipped tests
  and a non-zero exit code if any test fails or no tests are found. `--filter`
  selects tests by name.
- Test-only functionality (`std.test`, test discovery) is never loaded during
  normal script execution; the runner adds no startup cost to
  `lv <file.lv>`.

### 12.6 `fmt` — canonical formatter

- Built on a full-fidelity syntax tree that preserves comments, blank-line
  structure, and literal spellings (including quote style of strings and bytes
  literals and number literal spelling). Formatted-string literals are
  preserved verbatim (literal text and embedded expression spelling).
  Formatting is deterministic, idempotent, and semantics-preserving: formatted
  output must parse to the same abstract syntax tree and newline-aware
  statement structure.
- **Canonical style (single style, no option matrix):**
  - 2-space indentation per nesting level; no tabs.
  - K&R braces: block-opening `{` on the same line as its header, closing `}`
    on its own line; `} elif cond {`, `} else {`, `} else if ... {`,
    `} catch e {`, and `} finally {` on one line.
  - One statement per line; optional semicolons are omitted.
  - Target line width 100 columns; overlong expressions break after operators
    or commas with continuation indentation, while string literals and comments
    are never split. When a list/map literal, call argument list, or parameter
    list is forced multiline, it uses one element per line with a trailing
    comma.
  - Single spaces around binary/assignment operators and after commas and map
    colons; no padding inside parentheses/brackets. Unary `-` and `~` bind
    directly to their operand with no space; `not` takes one space (`not x`);
    lambdas use `x => expr`.
  - `enum` declarations put each variant on its own line with a trailing comma
    when multiline; variant field lists use the comma-separated record style
    and `{ field: value }` construction literals keep single spaces inside
    braces. `match` puts one arm per line as `pattern [if guard] => body`; a
    block arm's `{` stays on the arm line (`pattern => {`), and a zero-field
    variant is formatted without braces (`Color.Red`).
  - `elif` clauses follow the closing-brace style (`} elif cond {`,
    `} else {`). `else if` chains are written canonically with `elif`;
    reformatting the result reproduces the same text.
  - Parameter defaults and keyword arguments use single spaces around `=`:
    `function f(a, b = 10) {`, `f(1, timeout = 30)`.
  - Runs of blank lines collapse to at most one; comments keep their text and
    are placed on their own line or remain at end of line.
- `lv fmt <paths...>` rewrites files in place; `lv fmt --check
  <paths...>` writes nothing and exits `1` if any file would change, printing
  the file names.
- Formatting never depends on evaluation.

### 12.7 Shared front end and zero runtime cost

- All tools share one lexer, parser, diagnostics engine, and module resolver.
  The parser retains trivia (comments and spacing) for the formatter and
  linter.
- Tooling code is compiled into the same binary, but parsing for tools,
  resolver tables, and diagnostic rendering run only when the corresponding
  subcommand is invoked. Runner and REPL startup paths must not initialize
  tooling state (see §13.3).
- A stable diagnostic code accompanies each diagnostic so scripts, editors,
  and CI can key on codes while human-readable wording remains non-contractual
  (§15.2).

---

## 13. Performance, Footprint, and the Bytecode VM

This section specifies Levitas's performance goals, the 2026-12 reference
benchmark snapshot, footprint rules, and the bytecode VM design. The VM is the
execution engine (§13.4).

### 13.1 Performance goals

Levitas aims at the opposite end of the spectrum from heavyweight runtimes:

1. **Fastest cold start** among mainstream dynamic scripting languages in the
   benchmark class: process launch to the first printed line after typical
   initial setup (standard-library imports, constants, helper and type
   definitions, and config parsing), measured as time to first print rather
   than process exit—not an empty script and not a bare `print`.
2. **Lowest peak memory** in that class across real workloads.
3. **Competitive compute throughput**, reached by moving execution to a
   bytecode VM, without giving up goals 1 and 2.
4. **No regression without evidence.** Cold start and peak memory are
   regression-gated by `lang-bench` (§13.5).
5. **Memory safety and leak-freedom are non-negotiable.** No optimization, VM
   feature, or native module may introduce memory unsafety, undefined behavior,
   or leaks. "Lowest peak memory" also means flat memory over long-running
   workloads.

### 13.2 Reference benchmark snapshot (non-contractual)

Measurement: December 2026, `lang-bench` in `lang-bench/`. The same seven
algorithms are implemented in Levitas, Python, and TypeScript (Bun); five timed
repetitions after two warm-up process runs; medians reported. All seven
outputs agreed across runtimes.

Cold start (historical no-op-script baseline, median ms; predates the
realistic startup-script metric in §13.1): **Levitas 23.0**, Python 54.2,
Bun 34.9.

| algorithm | Python total (ms) | Bun total (ms) | Levitas total (ms) | Python peak (MiB) | Bun peak (MiB) | Levitas peak (MiB) |
|---|---:|---:|---:|---:|---:|---:|
| fib_recursive | 64.7 | 40.1 | 158.1 | 13.7 | 23.5 | 7.8 |
| grid_bfs | 105.6 | 50.3 | 555.0 | 14.0 | 31.8 | 7.9 |
| levenshtein | 64.8 | 40.5 | 204.5 | 13.8 | 25.8 | 7.9 |
| matrix_multiply | 65.4 | 41.0 | 143.7 | 14.0 | 25.3 | 7.9 |
| mergesort | 61.2 | 40.2 | 131.5 | 14.2 | 26.3 | 8.5 |
| sieve_primes | 82.0 | 45.4 | 399.2 | 16.0 | 30.2 | 21.1 |
| word_frequency | 64.1 | 42.1 | 45.1 | 15.6 | 27.5 | 10.8 |

Reading of this snapshot:

- **Cold start:** in the historical no-op baseline, Levitas was fastest (23.0 ms
  vs 34.9 ms Bun, 54.2 ms Python).
- **Memory:** Levitas has the lowest peak in six of seven workloads. The
  exception is `sieve_primes` (21.1 MiB vs Python's 16.0 MiB), which is a
  tracked memory target.
- **Throughput:** this snapshot was recorded before the bytecode VM became the
  execution engine. That baseline was slower than Bun on total time in every
  workload and slower than Python in six of seven; the exception was
  `word_frequency`, where Levitas (45.1 ms) beat Python (64.1 ms) but was
  still slower than Bun (42.1 ms). Closing that throughput gap remains an
  optimization target for the register-based bytecode VM (§13.4); cold start
  and memory take priority over throughput in every trade-off.

These numbers are a dated baseline for regression tracking, not a contractual
guarantee.

### 13.3 Cold-start and memory design rules

- **Nothing heavy on the startup path.** No prelude scripts, no eagerly
  initialized native modules, no background threads or runtime services, and
  no tooling initialization unless a tooling subcommand is invoked.
- **Lazy concurrency.** No OS thread, thread pool, task scheduler thread, or
  host async loop is started at startup. The root task executes on the calling
  thread; async executor state is allocated only when async operations/tasks
  are actually used. The first OS thread is created only by
  `std.isolate.spawn` or by backward support for an actually pending async
  host operation (for example the CLI's lazy `std.time.sleep` timer driver);
  never at startup and never for synchronous scripts (§6.7, §10.7).
- **Lazy project-root discovery.** The upward `levitas.toml` manifest search
  (§9.2) runs only when a source file actually contains top-level `import` or
  `from` declarations. Single-file scripts perform zero extra filesystem
  probes.
- **Lazy plugins.** Dynamic plugin loading performs no search-directory
  probing, file stat calls, or library loads at startup. Plugin search
  directories are consulted only during static loading for an imported
  single-identifier name with no project source file; programs with no such
  imports pay no plugin cost (§10.8).
- **Zero cost without shared handles.** Scripts that never create a `cell`,
  `task`, or `channel` never run or initialize the shared-handle cycle
  collector, and ordinary values carry no GC header bytes (§10.5, §10.7).
- **Lean defaults.** Keep runtime dependencies small; initialize optional
  subsystems (standard library modules, regex engine, host services) lazily on
  first use. The core concurrency executor, task/channel/transfer machinery,
  and host async polling use only Rust `std` primitives and add no external
  async runtime dependency.
- **Cheap values.** Preserve copy-on-write so copies stay pointer copies;
  avoid eager container copies, per-call captures beyond what semantics
  require, and unnecessary allocations in hot paths.
- **Compile only what is needed.** Tooling features (`fmt`, `lint`, `test`)
  and the VM compiler must fit inside the cold-start budget; the
  benchmark harness gates this.
- **Measure every change.** Cold start, total time, warm time, and peak memory
  are compared before and after performance-sensitive changes.

### 13.4 Bytecode VM

The runtime executes programs with a register-based bytecode VM. The specified
semantics in §§2–11 are the semantic reference, and conformance tests compare
the VM's observable behavior against it.

- **Pipeline:** lexer → parser → static resolver → bytecode compiler → VM.
  The resolver implements function-wide locals and frame slots (including free
  variables in parameter default expressions), free-variable capture sets,
  read-only binding flags for captured/imported bindings, uninitialized-local
  checks, `try`/`catch`/`finally` targets, async-function/suspend-point
  classification (including the contexts where `await` is legal, §6.7), and
  static classification of every variable reference (local slot, capture
  index, module-global slot, import slot, builtin, undefined, or dynamic
  fallback for REPL/host-injected names). It is shared with `lv lint` (§12.4),
  so lint and runtime agree on names and captures.
- **Compilation unit:** each module compiles to an immutable module code
  object holding a top-level function proto and child protos for function and
  lambda definitions. Compilation is a linear AST pass with no control-flow
  graph or graph-coloring register allocator: function-wide locals occupy fixed
  slot indices and expression temporaries are allocated and released with
  stack discipline. A proto carries its code words, constant pool, child proto
  table, parameter metadata, name table, compressed instruction-to-line map,
  and an async flag/resume-point metadata for async functions. The AST is not
  retained for compiled script modules; the REPL compiles snippets
  incrementally.
- **VM architecture:** register-based. A call frame owns a heap-allocated
  register array covering its local slots and expression temporaries; there is
  no separate operand stack. Instructions are fixed-width 32-bit words with an
  8-bit opcode, compact register and immediate layouts, and a wide escape for
  indices or jumps beyond the compact range. Execution uses a portable safe
  Rust dispatch loop; computed goto, guaranteed tail calls, JIT compilation,
  and executable memory are not part of the design.
- **Async frames and tasks:** an async function compiles to resumable VM
  frames. Calling it creates an unstarted task holding the proto, bound
  arguments, and receiver (if any) without running defaults or body. Starting
  the task pushes its frame; an `await` suspension saves the instruction
  pointer, register array/frame stack, and exception-handler state in the task
  and returns control to the isolate executor; resumption restores that state
  and continues at the await result instruction with the value or error.
  Loop backedges and call boundaries are synchronous cancellation safepoints
  that test the task's sticky pending cancellation flag and raise the
  `"cancelled"` error when unmasked; they never schedule or yield to another
  task. Suspended/active frames are collector roots; frame values and host
  handles are dropped deterministically on normal completion, error, or
  cancellation. There is no second execution engine.
- **Value and closure layout:** `Value` is a compact safe tagged value
  targeting two machine words (16 bytes on 64-bit targets): exact `i64` and
  `f64` numbers stay inline, builtins are interned compact ids, and oversized
  payloads such as module values are boxed. NaN boxing is rejected because
  full-range exact `i64` and `f64` values must both remain inline and
  undistorted. Closures capture only the free variables they actually reference
  as a compact immutable snapshot (for example `Rc<[Value]>`), eliminating
  full-frame `HashMap` cloning at definition time and on every call; captured
  bindings are read-only, so no per-capture copy-on-write map is needed. A
  capture whose outer local was uninitialized at definition time is stored as
  an uninitialized-capture marker and raises the uninitialized-local error if
  read. Values remain copy-on-write `Rc` handles for normal containers; cells
  and host values are shared handles; closures record their defining module and
  interpreter identity.
- **Variables, globals, and imports:** every function's static locals
  (parameters, the function's own name, and all function-wide bindings) have
  fixed slots; uninitialized reads raise the uninitialized-local error when
  executed. Module globals use module-owned slot storage with a defined state
  distinct from locals: reading a statically known global before its first
  assignment raises `undefined variable`, not an uninitialized-local error.
  Imports have separate read-only slots, and attempts to assign or mutate an
  imported binding or namespace raise the immutable error only if executed.
  References statically classified as undefined compile to instructions that
  raise `undefined variable` at runtime. Builtins resolve last and remain
  shadowable first-class values.
- **Calls, defaults, and keyword arguments:** a compiled function proto
  carries its parameter names (for keyword lookup), required/optional slot
  metadata, and compiled default code in its prologue. Argument expressions are
  evaluated left to right by the caller, which validates too many, unknown,
  duplicate, and missing required arguments against the callee's parameter
  table at the call site (preserving the call-site line) before any default
  expression is evaluated. Defaults for omitted optional parameters run left to
  right in the callee frame before the body. When the callee is statically
  known, keyword argument names resolve to parameter slots at compile time;
  otherwise they are checked at runtime against the function's parameter
  table. Formatted strings compile to a sequence of literal string parts and
  Display conversions of embedded expressions, evaluated left to right.
- **Assignment and places:** assignment, compound assignment, destructuring,
  and place mutation compile to instruction sequences that preserve the exact
  evaluation order of §§6.1 and 6.5: right-hand side first, index
  subexpressions left to right, then root-binding resolution, then
  copy-on-write descent through containers. Root-binding errors (captured
  binding, imported or namespace binding, uninitialized local, undefined
  variable) are raised at execution time in that order, never at compile time,
  so unreachable error paths do not fail.
- **Container representation:** small maps use linear scan; large maps switch
  to an auxiliary hash index while preserving insertion order. Because
  copy-on-write keys are immutable while stored, key hashes are stable; bytes
  hash by content; cells, tasks, channels, and identity host values hash by
  handle identity; whole-number floats in the `i64` range hash like the equal
  integer; NaN-containing keys are rejected (§4.8).
- **Enums and matching:** an enum type value is a shared nominal definition
  (declaration identity by handle); an enum value is a compact handle carrying
  the type handle, a variant index, and an immutable field array, so a variant
  test is a type-handle identity check plus an integer tag comparison and a
  `match` compiles to ordered tests or a tag jump table. Pattern field names
  resolve to field indices when the enum type is statically known and by name
  otherwise; pattern heads are resolved once at match entry, and pattern
  bindings write their preallocated function-wide local slots. Enum values are
  pure immutable data with no interior mutability and add no GC cost.
- **Bytes:** bytes values use a compact `Rc<Vec<u8>>` handle (no external
  byte-buffer crate is required): cloning copies the handle, and mutating
  methods or index assignment use `Rc::make_mut` for copy-on-write growth when
  uniquely owned. Slicing, concatenation, and repetition allocate new buffers;
  there are no shared byte views. Indexing and iteration yield exact integers
  0–255; hashing and equality use byte content; bytes are leaves with no
  nested `Value`s, so they add no GC cost.
- **Exceptions and unwinding:** `try`/`catch`/`finally` compile to per-proto
  exception-table metadata covering instruction ranges, so the normal path
  through a `try` region executes no handler bookkeeping. A throw or any
  catchable runtime error looks up the innermost covering handler in the
  current proto and unwinds frames until one is found. `finally` runs exactly
  once on every exit path — normal fallthrough, `return`, `break`, `continue`,
  thrown error, runtime error, or cooperative cancellation — using a
  compiler-lowered completion record; a non-normal `finally` outcome overrides
  the pending completion, and a `catch` body never catches its own errors.
  Handler metadata, register waterlines, and handler state are preserved across
  `await` suspends and restored on resumption; cancellation is raised as the
  catchable `"cancelled"` error at the next unmasked cancellation point (a
  suspending await, async channel/host operation, or synchronous VM
  backedge/call safepoint). Cancellation is persistent: catching it does not
  clear the task's pending request, so the next unmasked cancellation point
  raises it again; `std.task.shield` tasks and their descendants mask delivery
  for their lifetime, and async cleanup runs inside
  `await std.task.shield(...)`. Unwinding clears dead
  temporaries; frame registers, locals, and host handles are deterministically
  dropped when a frame exits. Every runtime error is catchable (§6.2).
- **Host calls and reentrancy:** native modules and host values run unchanged
  through the existing host interface. Synchronous host calls run to
  completion; host callbacks may re-enter the VM, each call running until its
  own frame returns, and host errors convert to catchable runtime errors at
  the calling instruction's line. Async host calls create lazy tasks whose
  `HostOp` is polled by the VM bridge on the owning isolate thread; wakers
  enqueue the task through the thread-safe ready queue, and an unmasked
  cancellation request calls the operation's cancel hook/drops it before
  raising the cancellation error; requests arriving while the task is shielded
  are recorded but do not cancel its operation (§10.6, §10.7). Native code
  never holds a borrow/lock guard across a call into the engine or across
  returning `Pending`.
- **Cells, tasks, channels, and cycle collection:** `std.cell` and tasks
  use shared handles collected by the isolate-local scoped collector of
  §10.5/§10.7 (temporary trial-decrement map over traceable shared-handle
  nodes during sweep, zero GC header bytes on ordinary values, zero cost when
  no shared handle exists). Channel handles held in isolate heaps are opaque
  external references to the global channel graph rather than local collector
  nodes. VM frame registers (including temporaries), suspended async task
  frames/results/waiter graphs, closure captures, and module globals and
  imports are local collector roots; collection safepoints occur at statement
  boundaries, await suspension/resumption, task completion, and after host
  returns. Cycles spanning isolates pass only through shared channels and are
  reclaimed by the thread-safe channel-graph collector over queued/waiting
  transfer snapshots (§10.7); transfer snapshots are owned index-arena graphs
  so snapshot-local cycles drop deterministically. Completed child frames/
  results and observed error state are pruned when no handle retains them
  (§6.7).
- **Adaptive optimization:** canonical module and proto bytecode is immutable
  and is never patched in place. Type feedback and specialized execution
  (quickening/type-specialized op variants, inline caches, builtin fastcalls,
  superinstructions) may be enabled only through lazily allocated feedback side
  storage for hot code, with the generic instruction as the deoptimization
  fallback. Feedback must not change observable behavior, error diagnostics,
  copy-on-write isolation, drop timing, cell collection behavior, or the
  cold-start and peak-memory gates. Bytecode is generated in-process from
  source and is never loaded as an untrusted serialized artifact, so no
  bytecode verifier runs on the startup path.
- **Acceptance criteria:**
  1. Observable semantics and diagnostics conform to the specification on the
     conformance test suite.
  2. No regression in cold start or peak memory versus the current baseline.
  3. Materially improved compute throughput so real scripts are practical.
  4. Native modules and host values run unchanged through the same host
     interface (with the async/isolate extensions of §§10.6–10.7).
  5. Memory safety, leak-freedom, and zero-GC-cost guarantees for scripts
     without shared handles remain intact.
  6. Cooperative scheduling order, structured task scope closing
     (including scope-close cancellation of siblings and per-owner error
     observation), persistent cancellation and shielding, transfer snapshots
     and module-environment transfer, cross-isolate channel ordering, and
     isolate-local plus cross-isolate channel cycle collection conform to
     §§6.7 and 10.7 on conformance and leak-regression tests.
- **No semantic shortcuts.** Optimizations may not weaken memory safety,
  copy-on-write isolation, deterministic errors, explicit type rules, or
  function-wide lexical semantics. Any proposal that trades cold start, memory,
  or safety for throughput requires an explicit spec revision.

### 13.5 Measurement and regression gate

- `lang-bench` (`lang-bench/`) is the cross-language reference harness: it
  compares the same algorithms across runtimes, verifies identical stdout and
  exit status, and reports medians for cold start (process spawn to first
  printed line of each runtime's realistic `coldstart/startup.*` script, after
  typical initial setup), total time, warm time, and peak memory. The internal
  criterion suite `levitas-bench` (`crates/bench/`)
  covers front-end, core value/operator, VM opcode/path, standard-library, and
  host-interop microbenchmarks for targeted optimization work.
- A change that regresses cold start or peak memory beyond measurement noise
  is rejected unless it also advances a stated goal and is documented in the
  spec. Leak-regression checks (long-running allocation/collection loops,
  repeated host-handle and callback lifecycles) are part of the same gate.
- New standard-library modules, VM features, and tooling are expected to add
  benchmark cases covering their startup and memory behavior.
- Concurrency tests cover persistent cancellation and shielding, nested
  `std.task.scope` lifetimes, cross-isolate channel cycles, transfer
  snapshot cycles, reachable module-environment transfer, and repeated
  task/channel/isolate lifecycles (§6.7, §10.7).

---

## 14. Language Status, Non-Goals, and Implementation Status

All design sections (§§2–13) are normative; there is no core-versus-future
split. This section records the stable commitments, candidates still under
consideration, deliberate non-goals, and the current implementation status and
remaining gaps of the 0.1.0 reference implementation.

### 14.1 Stable core commitments

The following are not expected to change as Levitas grows:

- Copy-on-write value semantics by default for containers and bytes,
  structural equality for containers, bytes, and errors, and explicit shared
  mutation only through `std.cell` handles and native host values.
- Nominal data types with value semantics: `record` product types and closed
  `enum` sum types with named fields and qualified variants; runtime-checked
  `match` expressions with guards, bindings, and a catchable no-match error,
  with static exhaustiveness advice only (§4.10, §4.11, §6.6).
- Explicit text/binary separation: `string` is an immutable Unicode scalar
  sequence, `bytes` is a COW byte buffer with integer byte values 0–255;
  conversions are explicit UTF-8 (`bytes(s)`, `b.decode()`), never implicit,
  and byte values are range-checked rather than truncated (§4.12).
- Memory safety without a general tracing garbage collector: Rust-enforced
  safety, validated host boundaries, deterministic reference counting for
  normal values, and a scoped collector only for cycles rooted at shared
  handles (`cell`, `task`, `channel`; zero cost for scripts that never create
  one). Leak-free ownership for host values and callbacks.
- Lexical scoping with function-wide locals, by-value closure capture,
  read-only captured/imported bindings, and module-global place mutation.
- Explicit truthiness (only `false` and `none`) and explicit type rules with no
  silent coercion; exact integer/float equality without lossy `i64`-to-`f64`
  casts.
- Explicit formatting and call ergonomics: opt-in `f"..."` formatted strings
  with `{expr}` Display interpolation; `elif` as `else if` sugar; default
  parameter values evaluated at call time and keyword arguments for
  user-defined functions, with positional-only built-in/method/native
  callables (§2.6, §3.2, §6.3).
- Catchable runtime errors as structured `error` values with deterministic
  unwinding and `finally` execution on every exit path.
- Single-binary, no-build-step execution with fast cold start and small peak
  memory (§13).
- A single register-based bytecode execution engine whose observable
  semantics conform to the specification.
- Concurrency architecture (settled and implemented, validated by the
  conformance and leak-regression suites of §13.5): isolates with private
  heaps execute in parallel, each isolate runs a cooperative single-threaded
  FIFO executor, async calls are lazy, tasks are structured under owners with
  persistent cooperative cancellation and explicit shielding, and values cross
  isolate boundaries by value transfer (cells become independent copies;
  channels and shared host values are the only shared concurrent handles)
  (§6.7, §10.7).
- Explicit channels are bounded (rendezvous or positive capacity; no unbounded
  channel) and all cross-boundary transfer is explicit and atomic.
- Readable word-form boolean operators and teaching-oriented diagnostics.

### 14.2 Under consideration (no commitment)

These are candidate ergonomics and features that may be adopted after
evaluation against §1.2 and §1.3. Appearance here is not a promise:

- String literal extensions: raw strings, triple-quoted/multi-line strings,
  `\u{...}` and `\xNN` escapes in string literals, and format specifications
  or conversion flags inside formatted-string interpolations.
- Ternary expressions and `do` blocks.
- Variadic parameters (`*args` / `**kwargs`), keyword-only parameters, a
  positional-only parameter marker for user functions, destructuring
  parameters, and richer destructuring assignment and loop patterns.
- Block-scoped declarations (`let`/`const`) and per-iteration loop variable
  scoping; syntactic sugar over cells.
- Bound method values (`f = obj.method`).
- C-style `for`, labelled `break`/`continue`, `loop`, `for ... else`.
- Compound bitwise assignment operators (`&=`, `|=`, `^=`, `<<=`, `>>=`);
  numeric literal separators, hex/binary/octal literals, and `inf`/`nan`
  literals.
- Richer patterns beyond §6.6: record destructuring patterns, list/map
  patterns, or-patterns, binding patterns with `@`, range patterns, and
  pattern tests in `if`/`while` conditions (`if`-`let`-style).
- Additional enum and record ergonomics: first-class variant constructors,
  positional payloads, default field values, field type annotations, methods
  on records or enums, and open/extensible enums. Records and enums
  themselves are settled (§4.10, §4.11, §6.6).
- Binary ergonomics beyond §4.12: zero-copy byte views/slices, bit-level
  `<<...>>`-style construction and binary pattern matching, split/join/replace
  and other byte-string methods, base64 helpers, additional text encodings
  (for example a `std.encoding` module), and typed numeric views over bytes.
- A `set` type, comprehensions, generators. If language-level generators are
  added, a generator value implements the iterator protocol of §10.3 so `for`
  and iterator consumers need no new rules.
- Channel select (waiting on multiple channels), task race/any combinators,
  and async timeout helpers. The v1 concurrency primitives provide explicit
  `spawn`, `scope`, `shield`, `await`, `cancel`, and bounded channel
  operations; channel waiter registration is the runtime's atomic multi-wait
  primitive (§10.7). Any future select/race/timeout combinator must be built
  on that atomic multi-endpoint registration (not by racing separate
  send/receive tasks), must preserve cancellation safety (no lost or consumed
  messages when waiters lose or are cancelled), and must keep deterministic
  FIFO waiter ordering.
- Additional `levitas.toml` tooling configuration keys beyond marking the
  project root.

### 14.3 Non-goals

These are deliberately excluded from the core language. Revisiting one
requires an explicit spec revision; they are not merely unimplemented:

- **Reference semantics for every value / shared mutable aliasing by default.**
  Shared mutation is opt-in through \`std.cell\`, channels, and host values;
  ordinary assignment, capture, and imports stay value-semantic or read-only,
  and cells are copied independently across isolate boundaries.
- **A general tracing garbage collector for ordinary values.** Normal COW
  values carry zero GC header bytes and never enter a tracing collector. A
  scoped cycle collector exists only for cycles rooted at shared handles
  (\`cell\`, \`task\`, \`channel\`; every possible cycle must pass through one);
  scripts that create none pay zero cost (§1.3, §10.5, §10.7).
- **A mandatory compile or build step to run a script**, a daemon, or heavy
  runtime services on the startup path.
- **Eager loading of the standard library or tooling** on the startup path for
  scripts that do not use them.
- **Macros or metaprogramming in the core**, user-defined operators, and
  operator overloading.
- **Wildcard imports, default exports, re-exports, relative dot imports, and
  circular imports** (§9.1).
- **Symbolic short-circuit boolean operators** (`&&`, `||`, `!`); word forms
  `and`, `or`, `not` are the readable spelling (`!=` remains valid; symbolic
  `&`, `|`, `^`, `~`, `<<`, `>>` are separate integer bitwise operators).
- **Class-based inheritance as a core abstraction.** Data modelling uses
  nominal records (§4.10), closed enums (§4.11) with `match` (§6.6), and
  composition; records and enums have no methods, prototypes, or inheritance.
- **Implicit text/binary coercion, implicit encodings, and silent byte
  truncation.** Strings and bytes never convert automatically; UTF-8 is the
  only core text encoding (other encodings are library concerns), and byte
  values outside 0–255 are errors (§4.12).
- **A global interpreter lock or shared-heap threads over ordinary values.**
  Parallelism uses isolates with private heaps and explicit value transfer;
  there is no shared-heap threading mode for ordinary Levitas values and no
  GIL.
- **Automatic preemptive/time-sliced scheduling of async tasks inside one
  isolate.** Tasks are cooperative and yield at explicit suspension points;
  synchronous cancellation checks at VM safepoints deliver cancellation but
  never schedule another task. CPU-bound work uses isolates or explicit
  `await std.task.yield_now()` (§6.7).

### 14.4 Current 0.1.0 implementation status

The 0.1.0 reference implementation implements the language semantics of
§§2–11 and includes the register-based bytecode VM (§13.4) as its execution
engine. The implemented language and runtime surface includes newline-aware
parsing, function-wide locals and by-value captures, read-only
captured/imported bindings and place semantics, exact integer/float numbers and
bitwise operators, NaN-key rejection, bytes, formatted strings, `elif`,
defaults and keyword arguments, records, enums, pattern matching, catchable
errors with `try`/`catch`/`finally`/`throw`, modules and imports with
project-root resolution, host values and native modules, the embedding API, the
scoped cycle collector for `std.cell`/`task`/`channel` shared-handle cycles,
the concurrency runtime of §§6.7 and 10.7 (async/await syntax and VM frames,
per-isolate FIFO task executors and structured scope closing, persistent
cooperative cancellation and shielding, nested `std.task.scope`/`std.task.shield`
tasks, bounded channels with atomic multi-wait registration, isolates with
transfer snapshots and reachable module-environment transfer, the channel-graph
cycle collector, the async host-operation ABI, and `std.time.sleep`), and the
bundled `std.cell`, `std.math`, `std.json`, `std.task`, `std.channel`,
`std.isolate`, `std.time`, `std.fs`, `std.env`, and `std.process` modules.
Features listed under Under consideration (§14.2) or as non-goals (§14.3) are
not implementation gaps.

The following gaps remain in 0.1.0; the specification is authoritative.

- **Standard library:** `std.test` and the remaining planned bundled modules
  (`std.random`, `std.regex`) are not yet implemented.
  (Specified in §10.5, §12.5.)
- **Dynamic native plugins:** runtime loading of shared libraries
  (`.dll`/`.so`/`.dylib`) through the versioned C ABI, automatic resolution
  from `<project-root>/src/` on import, the `levitas-abi` reference and Rust
  plugin SDK, and the CLI `--no-plugins` option (§10.8) are specified but not
  yet implemented in 0.1.0. The reference implementation loads only bundled
  and embedder-registered native modules.
- **Tooling:** the runner and REPL are complete. `lint` implements syntax,
  control-flow, and undefined-variable errors plus an initial style warning
  set (`shadowed-builtin`, `empty-block`, `float-equality`) and
  `--deny-warnings`; import-aware diagnostics, uninitialized-local and
  read-only-mutation checks, match exhaustiveness analysis, lint configuration,
  and additional rules remain to be built. `test` discovers `*_test.lv` files
  and runs each in a fresh interpreter environment with filename filtering;
  project-root-aware test imports, `std.test` registration and assertions,
  per-test reporting, and skip support remain to be built. `fmt` validates syntax and performs conservative
  whitespace normalization (line endings, trailing whitespace, blank-line runs,
  trailing newline) with in-place and `--check` modes; the full canonical
  layout pass and comment placement rules remain to be built. (Specified in
  §12.)

---

## 15. Compatibility and Change Policy

### 15.1 Versioning

- The specification is kept ahead of the implementation; the version number
  tracks the reference implementation release, while this document is the
  design target for the next implementation work. Pre-1.0 releases may add
  features and revise behavior, but each change is reflected in this document
  and noted in the changelog.
- Patch releases fix bugs and diagnostics without intentional semantic change.
  1.0 is expected to freeze the language contract, standard-library surface,
  embedding API, and CLI command interface.
- The specified language in §§2–11 is the semantic reference that conformance
  tests and the bytecode VM must match; remaining implementation gaps are
  tracked in §14.4.

### 15.2 Contract and reference details

- **Contractual:** values and their semantics, evaluation rules, error
  conditions and exit codes, error value `kind` categories (new kinds may be
  added; existing meanings stay stable), supported syntax, module resolution
  (including dynamic plugin search order and policy, §10.8),
  `levitas.toml` root discovery behavior, and (once implemented) tool
  subcommand exit codes. The exact C ABI layouts, symbol names, and version
  constants for dynamic plugins are defined by the separate versioned
  `levitas-abi` interface reference (§10.8).
- **Non-contractual:** exact diagnostic message wording, incidental
  implementation ordering not stated as a guarantee (for example the order in
  which independent diagnostics are emitted), benchmark numbers, and API names
  explicitly listed as remaining implementation choices (§15.4).
- When in doubt, a behavior is part of the contract only if this document
  states it as such or tests depend on it as language semantics.

### 15.3 Changing the specification

This is a living specification: all design sections (§§2–13) are normative and
kept ahead of the implementation. Designs may be revised by editing this
document before or during implementation; implementation work must follow the
current specification. Once behavior is implemented and covered by conformance
tests it joins the compatibility contract. Breaking changes after 1.0 follow a
deprecation period where feasible.

### 15.4 Remaining implementation choices

All previously tracked language-design questions (binding/mutation rules,
cells and cycle collection, newline termination, operator chaining, NaN keys,
map dot-calls, error handling, integers, host values, the iterator protocol,
records, enums and pattern matching, bytes, formatted strings, `elif`, default
and keyword parameters, the Rust host API, module root and imports,
namespace/import mutation, async/await semantics, task isolation/structured
scopes/cancellation, channel capacity/ordering, isolate transfer rules,
scheduler ordering, the concurrency module APIs, test API, and formatter style)
are settled and integrated into the relevant sections. Concurrency semantics
in §§6.7, 10.6, and 10.7 are settled and implemented, covered by the
conformance and leak-regression tests (§13.5); refinements follow §15.3. The
remaining choices are implementation details that do not change the language
contract:

- **Bytecode encoding details:** exact opcode mnemonics, operand bit layouts,
  and feedback/specialization thresholds are internal format details; they may
  evolve as long as the locked design and guarantees of §13.4 hold.
- **Remaining standard-library APIs:** exact exports and signatures of the
  planned modules `std.random` and `std.regex`, and the remaining assertion
  helper set in `std.test` (§10.5). `std.fs`, `std.math`, `std.json`,
  `std.time`, `std.env`, `std.process`, and the concurrency module APIs
  `std.task`, `std.channel`, and `std.isolate` (including their settled
  functions/methods of §§6.7, 10.5, 10.7) are settled; exact Rust
  trait/type names for host async operations and isolate factory hooks remain
  implementation details of §10.6.
- **Formatter edge cases:** layout details within the fixed canonical style
  (2-space indentation, K&R braces, 100-column target, semicolon-free
  statements) that preserve the same syntax tree and comments (§12.6).
- **Lint rule catalogue:** exact rule identifiers and default severities,
  configurable through `levitas.toml` (§12.4).
- **Rust host API names:** exact public type, method, and module-path names of
  the host and embedding API (§10.6) may be refined before 1.0; its semantics
  are settled.

ettled.

