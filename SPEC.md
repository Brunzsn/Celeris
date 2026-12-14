# Celeris Language Specification

Version: **0.1.0** (`celeris 0.1.0`)

This document specifies the Celeris language as implemented by the reference
interpreter in `src/` (`lexer.rs`, `parser.rs`, `ast.rs`, `value.rs`,
`interpreter.rs`, `main.rs`). It covers lexical structure, grammar, evaluation
semantics, the standard library, the CLI/REPL, and the exact error-message
reference.

---

## 1. Overview

Celeris is a small, dynamically typed, interpreted scripting language.

- **Values:** `none`, `bool`, `number`, `string`, `list`, `map`, `function`
  (plus internal builtin function values).
- **Numbers:** all numbers are IEEE-754 double-precision floats (`f64`). There is
  no separate integer type; an "integer" is any number with no fractional part
  within ±2^53.
- **Value semantics with copy-on-write:** every value is immutable from the
  outside. Assignment, parameter passing, returns, and closure capture copy a
  shared reference; mutation through a binding path-copies before writing, so
  aliases never observe each other's mutations.
- **No garbage-collection cycles:** functions capture variables by value at
  definition time; container mutation uses reference counting
  (`Rc::make_mut`).
- **No classes, exceptions, modules, or user-defined types.**
- Statements are newline-insensitive; blocks use `{ ... }`; semicolons are
  optional statement separators. `return` is the only line-sensitive
  construct.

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
function  if      else    while   for     in      return   break
continue  true    false   none    and     or      not
```

Everything else matching the identifier rule is a variable/name.

### 2.4 Identifiers

```
ident := ( ASCII_ALPHA | '_' ) ( ASCII_ALPHANUM | '_' )*
```

Only ASCII letters, ASCII digits, and `_` are permitted. Non-ASCII characters
cannot appear in identifiers (they produce `unexpected character '…'`).

### 2.5 Number literals

Numbers are decimal `f64` literals with no sign (sign is a unary operator):

- Digits `0-9` (no underscores, no hex/binary/octal).
- Optional fractional part `.` **only when followed by a digit**.
  `1.` lexes as number `1` followed by `.` (Dot).
- A leading-dot literal is accepted when `.` is followed by a digit: `.5` is
  `0.5`.
- Optional exponent `e`/`E` with optional `+`/`-`, consumed **only when at
  least one digit follows**. Thus `1e` lexes as number `1` then identifier `e`;
  `1e+3` is `1000`; `1e-2` is `0.01`.
- The text is parsed with Rust `str::parse::<f64>()`; an unlikely parse
  failure falls back to `0.0`. There is no literal syntax for `inf` or `nan`
  (they can still arise via arithmetic or conversion builtins).

### 2.6 String literals

Strings are delimited by double quotes `"…"` or single quotes `'…'`. Both
quote styles behave identically (no interpolation, no raw strings, no
multi-line strings).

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

### 2.7 Operators and punctuation

```
=   +=  -=  *=  /=  %=  **=   =>      .   ,   :   ;
+   -   *   **  /   %             ==  !=  <   <=  >   >=
and or not                       (   )   [   ]   {   }
```

Notes:

- `**` is power and `**=` is power-assign. `*=` is not confused with `**`.
- `!` alone is **not** an operator: it is a lex error
  `unexpected character '!' (use 'not' for negation, '!=' still works)`.
  `!=` is a valid token.
- `&` and `|` are not operators: lex errors
  `unexpected character '&' (use the word 'and')` and
  `unexpected character '|' (use the word 'or')`.
- Any other unrecognized character (including `@`, `#`, `$`, `?`, `~`, `^`,
  backtick, non-ASCII symbols) is `unexpected character 'X'`.
- The lexer always appends a single `Eof` token at the end of input.

### 2.8 Lex error format

`LexError` carries `msg`, `line`, `col`, and `is_eof`. Its display form is
`line:col: msg`. `is_eof` is true only for unterminated block comments and
unterminated strings (including terminated-by-EOF escapes); false otherwise.

---

## 3. Grammar

The following EBNF is descriptive of the recursive-descent parser. Whitespace
and comments may appear between any two tokens.

```ebnf
program        := statement* EOF ;

block          := '{' ( ';'* statement )* ';'* '}' ;
;; Semicolons are ignored everywhere between statements.

statement      := fn_def
                | if_stmt
                | while_stmt
                | for_stmt
                | return_stmt
                | 'break'
                | 'continue'
                | assignment
                | expression_stmt
                | ';' ;

fn_def         := 'function' IDENT '(' param_list? ')' block ;
;; Only when 'function' is immediately followed by IDENT.

param_list     := IDENT ( ',' IDENT )* ','? ;

if_stmt        := 'if' expr block ( 'else' 'if' statement | 'else' block )? ;

while_stmt     := 'while' expr block ;

for_stmt       := 'for' for_pattern 'in' expr block ;
for_pattern    := IDENT | list_literal ;   ;; list literal must contain only
                                           ;; identifiers / nested list literals

return_stmt    := 'return' ( expr )? ;     ;; value only if on the SAME line
                                           ;; as 'return' and can start an expr

assignment     := target assign_op expr ;
assign_op      := '=' | '+=' | '-=' | '*=' | '/=' | '%=' | '**=' ;
target         := variable | postfix_expr      ;; postfix must parse as Index/Get
                | list_literal                 ;; only for '=', pattern of names

expression_stmt := expr ;

expr           := or_expr ;

or_expr        := and_expr ( 'or' and_expr )* ;
and_expr       := not_expr ( 'and' not_expr )* ;
not_expr       := 'not' not_expr | equality ;
equality       := comparison ( ( '==' | '!=' ) comparison )* ;
comparison     := term ( ( '<' | '<=' | '>' | '>=' | 'in' ) term )* ;
term           := factor ( ( '+' | '-' ) factor )* ;
factor         := unary ( ( '*' | '/' | '%' ) unary )* ;
unary          := '-' unary | power ;
power          := postfix ( '**' unary )? ;     ;; right-associative
postfix        := primary postfix_op* ;
postfix_op     := '(' arg_list? ')'
                | '[' expr ']'
                | '[' slice ']'
                | '.' IDENT ;
arg_list       := expr ( ',' expr )* ','? ;
slice          := [ expr ] ':' [ expr ] [ ':' [ expr ] ] ;

primary        := NUMBER | STRING | 'true' | 'false' | 'none'
                | function_expr
                | IDENT '=>' expr
                | '(' ( param_list? '=>' expr | expr ) ')'
                | '[' ( expr ( ',' expr )* ','? )? ']'
                | '{' ( expr ':' expr ( ',' expr ':' expr )* ','? )? '}'
                | if_expr ;

function_expr  := 'function' IDENT? '(' param_list? ')' block ;

if_expr        := 'if' expr '{' expr '}' ( 'else' 'if' expr '{' expr '}' )*
                  ( 'else' '{' expr '}' )? ;
;; The else branch is optional and evaluates to none.
```

### 3.1 Statement termination and line sensitivity

- There is **no automatic statement termination beyond token grammar**. A
  statement ends when the next token cannot continue its expression/assignment.
  Semicolons are simply skipped.
- Consequently, a newline does not necessarily separate statements. For
  example:
  - `a\n(b)` parses as a call `a(b)`.
  - `a\n- b` parses as `a - b`.
  - `[1]\n[0]` parses as indexing `[1][0]`.
  - `x = 1\ny = 2` are two statements because a number cannot continue `1`.
- **`return` value rule:** `return` takes a value only if the next token is on
  the *same line* as `return` and the token can start an expression
  (`can_start_expr`). A value may **not** start with `function`, `while`,
  `for`, `return`, `break`, `continue`, `else`, `}`, `;`, or EOF.
  `return if cond { a } else { b }` **is** allowed because `if` can start an
  expression. `return` followed by a newline returns `none`.
- `if`, `while`, `for`, `else`, and `function` **statements** always use braced
  blocks. There is no standalone block statement: `{ ... }` in expression
  position is a map literal.

### 3.2 Statement details

- **Function definition statement** `function name(params) { body }`: recognized
  only when `function` is followed by an identifier. Defines `name` in the
  current binding scope (innermost function frame's locals, or globals at top
  level) as a function value that captures visible locals by value.
  If `function` is not followed by an identifier in statement position, it is
  parsed as an expression statement containing a function expression (value
  discarded unless used).
- **`if` statement:** `else if` chains share one closing `}` (C/JS style).
  The condition uses truthiness.
- **`for` statement:** supports `for x in iterable { }` and destructuring
  patterns `for [a, b] in iterable { }`, including arbitrarily nested list
  patterns `for [a, [b, c]] in iterable { }`. The pattern after `for` is
  parsed as a single list literal (or identifier) so the loop's `in` is not
  consumed as the membership operator. Invalid pattern syntax produces
  `invalid loop pattern (expected a name or [names])` (line = pattern token
  line, col 1 in the error object).
- **`break` / `continue`:** allowed syntactically anywhere; runtime errors if
  not inside a loop (see §7).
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
  displayed; see §9.2).

### 3.3 Expression details

- **Precedence, lowest to highest:**
  1. `or` (left-associative, short-circuiting)
  2. `and` (left-associative, short-circuiting)
  3. `not` (prefix, right-recursive; binds **looser** than comparisons, so
     `not a == b` means `not (a == b)`)
  4. `==`, `!=` (left-associative, may chain: `a == b == c` is
     `(a == b) == c`)
  5. `<`, `<=`, `>`, `>=`, `in` (left-associative, may chain)
  6. `+`, `-` (left-associative)
  7. `*`, `/`, `%` (left-associative)
  8. Unary `-` (prefix, right-recursive; binds **tighter** than `**` on its
     left, so `-2 ** 2` is `-(2 ** 2) = -4`, and `--x` is allowed)
  9. `**` (right-associative: `2 ** 3 ** 2 = 2 ** (3 ** 2) = 512`; the
     right operand is parsed as unary, so `2 ** -1` is valid)
  10. Postfix: calls, indexing/slicing, `.name` attribute access (left-to-right
      chaining, e.g. `f(x)[0].name.y`)
  11. Primary literals, grouping, lists, maps, functions/lambdas, if-expressions

  Note: there is **no unary plus** (`+5` is a parse error) and no ternary
  `?:` operator (use `if`-expression). `not` is the only word unary operator.
- **`if` expression:** `if cond { expr } else if cond { expr } else { expr }`.
  Each branch contains exactly **one expression** (not a statement block; no
  semicolons). The `else` chain is optional; a missing `else` evaluates to
  `none`. Only the selected branch is evaluated.
- **Function expressions:** `function [name](params) { body }`. The name is
  optional. A named function expression binds its own name inside its call
  frame (usable for recursion) but does **not** define that name in the
  enclosing scope.
- **Arrow functions (lambdas):** `x => expr` (single parameter) or
  `(p1, p2) => expr` (zero or more parameters, optional trailing comma).
  The body is a single expression, desugared to `{ return expr }`. An arrow
  is recognized after `IDENT` immediately followed by `=>`, or when a
  parenthesized parameter list is immediately followed by `=>` (matching
  parentheses are scanned; only the matching `)` followed by `=>` triggers
  arrow parsing). Arrow parameters must be identifiers.
- **List literals:** `[a, b, c]`, empty `[]`, optional trailing comma.
- **Map literals:** `{k: v, ...}`, empty `{}`, optional trailing comma. Keys
  are arbitrary expressions evaluated left-to-right; duplicate equal keys keep
  the first key's position and take the last value.
- **Call arguments:** `f(a, b)`, optional trailing comma, zero or more args.
- **Slicing:** `obj[start:stop]`, `obj[start:stop:step]`; any part may be
  omitted: `obj[:]`, `obj[start:]`, `obj[:stop]`, `obj[::step]`,
  `obj[start::step]`, `obj[::]`. `obj[expr]` without a colon is indexing.
- **Attribute access:** `obj.name` requires `name` to be an identifier.
  `obj.name` as the direct callee of a call (`obj.name(args)`) is dispatched
  as a method call; otherwise it reads a map key.

---

## 4. Values and Types

### 4.1 Type summary

| Type | `type()` result | Literal / construction | Mutable? |
|---|---|---|---|
| None | `"none"` | `none` | n/a |
| Bool | `"bool"` | `true`, `false` | n/a |
| Number | `"number"` | numeric literals, arithmetic | n/a (immutable) |
| String | `"string"` | `"…"`, `'…'` | immutable |
| List | `"list"` | `[...]` | mutable through places (COW) |
| Map | `"map"` | `{k: v, ...}` | mutable through places (COW) |
| Function | `"function"` | `function…`, `… => …` | immutable value |
| Builtin | `"function"` | resolved identifier | immutable value |

- Builtin functions are values (`Value::Builtin(name)`) with `type()` equal to
  `"function"`. They print as `<builtin name>`; user functions print as
  `<fn name>` (named) or `<function>` (anonymous).

### 4.2 Truthiness

Only two values are falsy:

- `false`
- `none`

Everything else is truthy, including `0`, `0.0`, `""`, `[]`, `{}`, functions,
and builtins (Lua-like truthiness).

Used by: `if`/`while` conditions, `if` expressions, `and`, `or`, `not`,
`boolean()`.

### 4.3 Value semantics / copy-on-write

- Every value is represented by a cheaply cloned handle; `Rc` makes mutation
  copy-on-write (`Rc::make_mut`): a list or map is cloned only if its handle is
  currently shared.
- Assigning a variable, passing an argument, returning a value, storing into a
  container, and capturing a variable all copy the handle. Therefore:
  ```celeris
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
- Strings are completely immutable; there is no in-place string mutation.

### 4.4 Equality (`==`, `!=`)

`==` compares values structurally; values of different types are never equal
(except that all function/builtin values report type `function`):

- `none == none` is true.
- `bool`: by value.
- `number`: IEEE `f64` equality (`-0 == 0` true; `NaN != NaN`).
- `string`: by content.
- `list`: same length and element-wise equal (recursively).
- `map`: same number of pairs and every key of the left map has an equal key in
  the right map with an equal value (**order-insensitive**). Lookup uses
  `==`.
- `function`: **reference identity** (`Rc::ptr_eq`). Only aliases/copies of the
  exact same function value are equal; two separately evaluated function
  expressions are not equal even with identical bodies. `copy()` returns the
  same reference, so `f == f.copy()` is true.
- `builtin`: equal when the builtin names are equal (e.g. two lookups of
  `print` are equal).
- `!= ` is the negation of `==`.
- Map keys may be any value and are compared using this same equality.

### 4.5 Ordering (`<`, `<=`, `>`, `>=`, `min`, `max`, `sort`)

- Only `number` vs `number` (via `partial_cmp`; comparing NaN raises
  `cannot compare NaN`) and `string` vs `string` (lexicographic by Unicode
  scalar order) are comparable.
- Any other type combination raises
  `cannot compare TYPE and TYPE`.
- Chained comparisons are left-associative: `1 < 2 < 3` is
  `(1 < 2) < 3` → `true < 3` → error (no chained-comparison semantics).

### 4.6 Number formatting

`format_number(n)`:

- `n == 0.0` (including `-0.0`) → `"0"`.
- Finite, integral (`fract() == 0`), and `|n| <= 9_007_199_254_740_992` (2^53) →
  formatted as a 64-bit integer with no decimal point.
- Otherwise formatted with Rust's `Display` for `f64` (shortest round-trip
  decimal representation; `inf`, `-inf`, `NaN` as printed by Rust).

### 4.7 Display vs repr

**Display** (`print`, `string()`, string interpolation in `join()`, and
top-level elements):

| Value | Display |
|---|---|
| `none` | `none` |
| `true` / `false` | `true` / `false` |
| number | `format_number(n)` |
| string | raw contents, no quotes |
| list | repr form: `[elem, elem]` |
| map | repr form: `{key: value}` |
| named function | `<fn name>` |
| anonymous function | `<function>` |
| builtin | `<builtin name>` |

**Repr** (used inside containers and for REPL results):

- string: Rust debug quoting, e.g. `"hi"`, with escapes (`\"`, `\\`, `\n`,
  `\r`, `\t`, `\0`, `\u{...}` for other control characters as Rust
  `{:?}` produces);
- list: `[` + elements' repr joined by `", "` + `]`;
- map: `{` + `key_repr: value_repr` joined by `", "` + `}` (insertion order);
- all other types use Display.
- Examples: `[1, "a", none]`, `{"k": [1, 2]}`, `[]`, `{}`.

### 4.8 Maps: insertion order

A map is an ordered list of `(key, value)` pairs.

- Iteration (`for k in map`), `keys()`, `values()`, `items()`, repr, and
  equality-agnostic storage all expose private **first-insertion order**.
- Replacing the value of an existing equal key **keeps that key's original
  position** (`map_insert`).
- Adding a new key appends it at the end.
- Duplicate keys in a map literal are folded left-to-right: the first
  occurrence fixes position, later values replace the value.

### 4.9 Strings: Unicode

- String length, indexing, slicing, `find()`, and iteration operate on
  **Unicode scalar values (`char`)**, not bytes.
- A string index or iteration step yields a one-character string.
- `upper()`/`lower()` use Rust's full Unicode case mapping.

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

### 5.2 Arithmetic

| Op | Operand types | Result / notes |
|---|---|---|
| `-` (binary) | number, number | `x - y` |
| `-` (unary) | number | `-x`; otherwise `operand of '-' must be a number, got TYPE` |
| `+` | number + number | sum |
| `+` | string + string | concatenation (new string) |
| `+` | list + list | new list concatenation (shallow handles) |
| `+` | anything else | `cannot add TYPE and TYPE` |
| `*` | number * number | product |
| `*` | string * number, number * string | repetition by integer count |
| `*` | list * number, number * list | repetition by integer count |
| `*` | anything else | `cannot multiply TYPE and TYPE` |
| `/` | number / number | float division; divisor `0.0` (incl. `-0.0`) → `division by zero` |
| `%` | number % number | Rust `f64 %` remainder (sign of dividend); divisor 0 → `division by zero (in '%')` |
| `**` | number ** number | `x.powf(y)` |
| `-`/`/`/`%`/`**` | non-number | `left operand must be a number, got TYPE` (or `right operand must be a number, got TYPE`, checked left then right) |

Repetition rules (`repeat`):

- The count uses `to_i64` (`repeat count`): must be a number, finite, integral
  (`fract()==0`), and `|n| <= 2^53`, otherwise
  `repeat count must be an integer` / `repeat count must be a number, got TYPE`.
- `count <= 0` returns empty string / empty list.
- `count > 1_000_000` is an error: `repeat count is too large`.
- Non-string/list repeats never reach this (error `cannot multiply ...`).

### 5.3 Membership (`in`)

`x in right`:

- `right` is a **list**: true if any element `== x`.
- `right` is a **map**: true if the map has a key `== x`.
- `right` is a **string**: `x` must be a string (otherwise
  `left side of 'in' for a string must be a string, got TYPE`); returns
  substring test `right.contains(x)`.
- Otherwise: `right side of 'in' must be a list, map or string, got TYPE`.

### 5.4 Indexing

`base[key]`:

- **List:** key must be an integer (see §5.7) → index; negative indices count
  from the end (`idx = i + len`). Out of range:
  `index out of bounds: {i} (length {len})` (message shows the original
  possibly-negative `i`).
- **String:** integer index by Unicode scalar; returns one-character string.
- **Map:** key may be any value; uses `==`. Missing key:
  `key not found: REPR`.
- **Other types:** `cannot index REPR (type TYPE)`.

### 5.5 Attribute access (`.name`)

- On a **map**: equivalent to `map["name"]`. Missing key:
  `key not found: "name"`. A map can be accessed with `m.name` only if the key
  is the string `"name"`.
- On any **non-map**: reading `x.name` is an error even for types with methods:
  `TYPE has no attribute 'name' (methods must be called)`. To invoke a method
  you must call it (`x.name(...)`); extracting it as a value is not supported.

### 5.6 Slicing

`base[start:stop:step]` supports **lists** and **strings** only; otherwise
`cannot slice REPR (type TYPE)`.

- `start`, `stop`, `step` are evaluated left-to-right when present and must be
  integers via `to_i64`, with error labels `slice index` / `slice step`
  (`must be an integer` / `must be a number, got TYPE`; non-finite,
  fractional, or `|n| > 2^53` numbers are not integers).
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
- Result is a new list (elements cloned as handles) or new string.

### 5.7 Integer requirement (`to_i64`)

Operations needing an integer index/repeat count/range bound/slice bound/exit
code accept only a `number` that is:

- finite (`is_finite()`),
- integral (`fract() == 0.0`),
- `|n| <= 9_007_199_254_740_992` (2^53).

If it is a number but fails: `{what} must be an integer`.
If it is not a number: `{what} must be a number, got TYPE`.
(`what` is e.g. `index`, `insert index`, `repeat count`, `slice index`,
`slice step`, `range() argument`, `exit() argument`.)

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
- `for` evaluates the iterable expression once, converts it to a snapshot
  list of items (`iter_items`), and iterates:
  - **list:** elements in order;
  - **map:** keys in insertion order;
  - **string:** one-character strings for each Unicode scalar;
  - otherwise: `cannot iterate over TYPE`.
  Mutating the source container inside the loop does not change the already
  captured items. Each iteration binds the loop pattern via assignment into
  the current binding scope, then executes the body. `break` exits, `continue`
  proceeds to the next item, `return` propagates. The loop variable remains
  bound after the loop (or retains its last value) because there is no block
  scope.
- **Loop pattern binding** (`bind_pattern`): a variable binds directly; a list
  pattern requires a **list** value of **exact same length**, recursively else:
  - `cannot destructure REPR (type TYPE) as a list`
  - `cannot destructure list of length {n} into {m} names`
  Any other pattern is `invalid destructuring pattern`.

### 6.2 Flow control outside valid contexts

- `return` outside a function (top-level script): runtime error
  `'return' outside a function` (in file mode with line 0, so displayed without
  `line N:`; in REPL with the statement's line).
- `break` outside a loop: `'break' outside a loop`.
- `continue` outside a loop: `'continue' outside a loop`.
- A `break`/`continue` inside a function body called from within a loop does
  not break the caller's loop: the call returns the flow to `call_value`,
  which reports `'break' outside a loop` / `'continue' outside a loop`.

### 6.3 Functions and calls

- Calling a user function checks **exact arity**:
  `function 'NAME' expects N argument(s), got M` (anonymous shown as
  `<function>`). No defaults, variadics, or keyword arguments.
- Calling a non-callable value:
  `cannot call value of type TYPE (SHORT)`, where `SHORT` is the value's repr
  truncated to the first 40 characters with `...` appended when longer.
- On call, a new frame is pushed:
  - its `locals` gets the function's own name bound to the function value (if
    named), enabling recursion without self-referential cycles;
  - parameters are bound left-to-right into `locals` in order (duplicate
    parameter names are not rejected by the parser; a later duplicate
    overwrites an earlier one);
  - its `captured` map is a clone of the function's captured snapshot.
- The body runs as a block. Falling off the end returns `none`.
  `return expr` returns the value; bare `return` returns `none`.
  `return` inside nested blocks/loops returns from the function.
- **Evaluation order for calls:** for non-method calls, the callee expression
  is evaluated first, then arguments left-to-right. For **method calls**
  (`recv.method(args)`), **arguments are evaluated first (left-to-right), then
  the receiver** (if it must be evaluated). For `sort`, arguments are evaluated
  first and the receiver after.

### 6.4 Scoping and closures

There is **no block scope**: `if`, `while`, `for`, and function bodies do not
create lexical scopes. A binding is always created/updated in either the
innermost function call frame's `locals` or, at top level, in `globals`.

- **Lookup order (`lookup`):** from innermost frame to outermost frame, check
  that frame's `locals`, then that frame's `captured`; after all frames, check
  `globals`; finally, if the name is a builtin name, produce
  `Value::Builtin(name)`; else `undefined variable 'NAME'`.
- **Bare assignment (`assign_var`):** if inside any function call, insert/update
  the name in the **current (innermost) frame's `locals`**; at top level,
  insert/update in `globals`. Therefore assignment inside a function can never
  update an outer/global variable directly — it creates/updates a local in the
  current call frame (shadowing any captured/local/global value). Global
  variables are read dynamically if not shadowed, and can be mutated in place
  through indexed/attribute paths only when the root resolves via
  `find_binding_mut` (which searches frames then globals).
- **Capture is by-value snapshot at function definition time
  (`snapshot_captured`):** when a function value is created (function definition
  statement, function expression, or arrow desugaring at evaluation time), the
  interpreter copies all currently visible locals and captured maps from **all
  active frames**, outermost to innermost, into a new `HashMap` stored in the
  function value. Later reassignments in the defining scope do not affect the
  function's captured snapshot; the function sees the values as of definition
  time. Values inside the snapshot are shared handles (copy-on-write), so
  mutation inside a call path-copies and never disturbs the defining scope.
- **Captured mutation inside a call:** modifications to a captured container
  made through a place (`x.append(1)`, `x[0] = 2`, `x.items()`) update the
  current call frame's mutable `captured` entry only (the frame gets a fresh
  clone of the snapshot map on each call). Such changes are visible for the
  remainder of that call but do **not** persist to the defining scope or to
  other/later calls.
- **Compound assignment to a variable** (`x += v`): looks up the old value via
  `lookup` (so captured/global values can be read), applies the binary
  operator, then stores via `assign_var` (current local or global). Thus
  `x += 1` inside a function shadows `x` as a local rather than updating an
  outer/global `x`.
- **Recursion:** named function values bind their own name in the call frame,
  so nested function definitions can recurse even though the enclosing name
  lookup may not exist at top level. Top-level functions can recurse and be
  mutually recursive through dynamic global lookup (globals are not captured).
- **Builtins:** builtin names are ordinary identifiers resolved last in
  `lookup`. They can be shadowed by locals/parameters/captured variables/globals
  and can be used as first-class function values (e.g. `p = print; p(1)`).
  Builtin values are not mutable places (there is no binding to mutate).

### 6.5 Assignment and mutation places

An assignment target is either a destructuring list pattern or a **place**.

**Destructuring assignment** (`[a, [b, c]] = expr`):

- Only plain `=` is allowed on list-literal targets (compound operators are
  parse errors `invalid assignment target`).
- The RHS is evaluated first, then `bind_pattern` assigns names recursively
  with `assign_var` (current frame locals / globals). Errors as in §6.1.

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
5. Resolve the root in `find_binding_mut` (innermost frame locals, then
   captured, then globals). If not found: `undefined variable 'ROOT'`.
6. Descend intermediate segments with `descend_mut`, path-copying each
   container with `Rc::make_mut`:
   - **Index into list:** resolves integer index (negative allowed); index must
     be in bounds (otherwise `index out of bounds`); descends into that element.
   - **Index into map:** key must already exist (compared with `==`); missing:
     `key not found: REPR`. Descends into the value.
   - **Key on map** (`.name` intermediate): key string `"name"` must already
     exist; missing: `key not found: "name"`. Descends into the value.
   - **Index into string:** `cannot mutate through a string index (strings are
     immutable)`.
   - **Key on non-map:** `cannot access '.name' on TYPE`.
   - **Index on other type:** `cannot index REPR (type TYPE)`.
7. Write the final segment with `set_final`:
   - **Index on list:** integer index (negative allowed), must be in bounds
     (otherwise `index out of bounds: {i} (length {len})`), replaces element.
   - **Index on map:** `map_insert` — replaces value if an equal key exists
     (keeping position), otherwise **inserts a new key at the end**.
   - **Key on map:** inserts/replaces key string as above.
   - **Index on string:** `strings are immutable: cannot assign to a string index`.
   - **Key on non-map:** `cannot assign '.name' on TYPE`.
   - **Index on other type:** `cannot assign index on REPR (type TYPE)`.

Notes:

- Place assignment creates a container mutation only along the path; if the
  root value is shared with another variable, the root is copied first
  (copy-on-write), so the other variable is unaffected.
- A root that is only a builtin name (not bound) is not found by
  `find_binding_mut`: indexing/attribute assignment to an unbound builtin name
  reports `undefined variable 'NAME'`.
- Assignment itself has no value and cannot be used inside expressions.

---

## 7. Methods

Method call syntax is `receiver.method(args...)` (a Call whose callee AST node
is `Get`). There is no way to partially apply or retrieve a bound method as a
value.

### 7.1 Dispatch and mutation semantics

- Arguments are evaluated first, left-to-right; then dispatch:
  - `method == "sort"` is handled specially for **any** receiver (see §7.2).
  - Otherwise, if the receiver AST is a `Var`, `Index`, or `Get` rooted at a
    variable place, the interpreter resolves the place (`place_parts` →
    `place_mut`) and invokes the method on the **actual binding in place**.
    Each container level is path-copied via `Rc::make_mut`, so mutation affects
    the variable (and its path only) while preserving copy-on-write isolation
    from aliases. Resolving the place requires the root variable to be bound
    (builtin-only names are not places: e.g. `print.copy()` errors
    `undefined variable 'print'` unless `print` was assigned first).
  - Otherwise (receiver is a literal, call result, parenthesized non-place,
    etc.), the receiver is evaluated to an owned temporary and the method is
    applied to that temporary; any mutation is discarded. The method's return
    value is still returned (useful for `pop`, `join`, `copy`, etc.).
- `copy()` is accepted with **0 arguments on any value** (checked before the
  type-specific dispatch) and returns a handle clone of the receiver
  (copy-on-write snapshot).
- Calling a method on a value of type `none`, `bool`, `number`, or
  `function` (other than `copy`) yields `TYPE has no method 'NAME'`.
- Unknown methods on a container type yield `list has no method 'NAME'`,
  `map has no method 'NAME'`, or `string has no method 'NAME'`.
- Every method checks arity; mismatches give
  `NAME() expects ARITY argument(s), got N`, where ARITY lists allowed counts
  joined by `" or "` (e.g. `pop() expects 0 or 1 argument(s), got 2`).

### 7.2 `sort()` (lists)

`list.sort()` / `list.sort(key_function)`:

- Arity 0 or 1 (`sort() expects 0 or 1 argument(s), got N`).
- The receiver (after evaluating arguments) must evaluate to a **list**, else
  `sort() must be called on a list, got TYPE`.
- A snapshot of the receiver's items is taken, then keys are computed:
  - no argument: keys are the items themselves;
  - with argument: keys are produced by calling the key value with each item
    as its single argument, in item order. Any call error propagates.
- Non-empty keys must be **all numbers or all strings**; otherwise
  `sort() keys must be all numbers or all strings` (empty lists sort trivially).
- Sorting is **stable ascending** using `compare_values`; ties preserve
  original relative order. Because keys are pre-validated, comparison cannot
  fail during sorting (numbers use partial_cmp, strings lexicographic).
- The sorted result is written back into the receiver **only if** the receiver
  is a place rooted at a variable (`Var`, `Index`, `Get` rooted at `Var`);
  otherwise the sorted temporary is discarded.
- Always returns `none`.

### 7.3 List methods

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
| `copy()` | 0 | list | Handle clone (any-value method). |

### 7.4 Map methods

| Method | Arity | Returns | Semantics / errors |
|---|---|---|---|
| `length()` | 0 | number | Number of key-value pairs. |
| `keys()` | 0 | list | Keys in insertion order. |
| `values()` | 0 | list | Values in insertion order. |
| `items()` | 0 | list | List of `[key, value]` 2-element lists in insertion order. |
| `get(key[, default])` | 1 or 2 | value | Value for key (by `==`), or `default` if provided, else `none`. Does not error on missing. |
| `pop(key[, default])` / `remove(key[, default])` | 1 or 2 | value | If key exists: removes the pair and returns its value (order of remaining keys preserved). If missing: returns `default` if provided; otherwise error `key not found: REPR`. |
| `set(key, value)` | 2 | none | Inserts key with value; existing equal key has its value replaced in place (keeps position); new key appended at end. |
| `contains(key)` / `has(key)` | 1 | bool | Whether the key exists (by `==`). |
| `clear()` | 0 | none | Removes all pairs. |
| `copy()` | 0 | map | Handle clone (any-value method). |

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
| `copy()` | 0 | string | Handle clone (any-value method). |

### 7.6 Any-value method

| Method | Arity | Semantics |
|---|---|---|
| `copy()` | 0 | Returns a clone of the receiver handle (shared immutable snapshot, copy-on-write). Works on all value types, including lists, maps, strings, numbers, none, bool, functions, builtins. |

---

## 8. Builtin Functions

Builtin names (resolved when no local/captured/global shadows them):

```
print  length  type  string  integer  float  boolean  enumerate
range  input   args  now   abs     min      max      exit
```

Builtin values are first-class: they can be stored in variables, passed as
arguments, compared (by name), and printed (`<builtin name>`).

| Builtin | Arity | Returns | Semantics / errors |
|---|---|---|---|
| `print(...)` | any (0+) | none | Formats each argument with Display, joins with a single space, prints a newline to stdout. |
| `length(x)` | 1 | number | String char count, list length, or map pair count. Other types: `length() of REPR (type TYPE)`. |
| `type(x)` | 1 | string | Type name: `none`, `bool`, `number`, `string`, `list`, `map`, or `function` (for both user functions and builtins). |
| `string(x)` | 1 | string | Display formatting of `x` (strings unchanged; containers rendered in repr form). |
| `boolean(x)` | 1 | bool | Truthiness of `x` (only `false`/`none` false). |
| `integer(x)` | 1 | number | Convert to integer-valued number (stored as f64): number → finite numbers truncate toward zero (non-finite → `cannot convert number to integer`); bool → 0/1; string → trimmed text parsed as f64, must parse and be finite, then truncated; parse failure `invalid integer: "TEXT"` (Rust debug quoted). Other types: `cannot convert TYPE to integer`. |
| `float(x)` | 1 | number | Number → itself; bool → 0.0/1.0; string → trimmed text parsed directly as f64 (failure `invalid float: "TEXT"`; Rust's float parser accepts forms like `1e3`, `inf`, `NaN`). Other types: `cannot convert TYPE to float`. |
| `abs(x)` | 1 | number | Absolute value; non-number: `abs() argument must be a number, got TYPE`. |
| `min(a, ...)` / `max(a, ...)` | 1+ | value | Returns the smallest/largest argument (original value, not converted) using `compare_values` ordering (numbers among numbers, strings among strings; NaN/incomparable error). Zero args: `min() expects at least 1 argument, got 0` / `max() expects at least 1 argument, got 0`. Ties keep the earlier argument. |
| `enumerate(x)` | 1 | list | Returns list of `[index, value]` pairs (0-based numbers). `x` may be a list (elements), string (chars), or map (keys in insertion order); otherwise `enumerate() expects a list, string or map, got TYPE`. |
| `range(stop)` / `range(start, stop)` / `range(start, stop, step)` | 1–3 | list | All arguments must be integers via `to_i64` (label `range() argument`). Defaults: start 0, step 1. `step == 0` → `range() step must not be zero`. If `(stop - start) * step < 0` (saturating multiply) returns empty list. If `|(stop - start) / step| > 10_000_000` → `range() is too large`. Produces half-open arithmetic sequence `[start, start+step, ...]` while `step > 0 ? i < stop : i > stop`; each element is a number. |
| `input([prompt])` | 0 or 1 | string | If prompt given, prints it via Display without newline and flushes stdout. Reads one line from stdin; strips trailing `\n` and `\r` characters (`trim_end_matches(['\n','\r'])`). EOF yields `""`. Read error: `input() failed: OS_ERROR`. |
| `now()` | 0 | number | Milliseconds (f64) elapsed since the first call to `now()` in this process (monotonic relative clock initialized once via `OnceLock`), not a wall-clock timestamp. |
| `args()` | 0 | list | List of script arguments (strings) passed after the source file path on the command line. Empty in REPL or when none passed. |
| `exit([code])` | 0 or 1 | (never returns) | Immediately terminates the process with the given exit code (integer via `to_i64`, label `exit() argument`, cast to `i32`; default 0). |

Builtin arity errors use `NAME() expects ARITY argument(s), got N` (for
`min`/`max` special-cased as above).

---

## 9. CLI and REPL

### 9.1 Command-line interface

Invocation forms:

```
celeris                           start interactive REPL
celeris <file.cel> [args...]      run a Celeris program
celeris --help | -h               print help (exit 0)
celeris --version | -V            print version: "celeris 0.1.0" (exit 0)
```

Argument handling details (`run()` in `main.rs`):

- 1 argument (program name only) → REPL.
- 2 arguments:
  - `--help` or `-h` → help text, exit 0;
  - `--version` or `-V` → `celeris 0.1.0`, exit 0;
  - otherwise → run file with no script args.
- 3+ arguments where `args[1]` is not one of the recognized flags → run file
  `args[1]` with script args `args[2..]`.
- 3+ arguments where `args[1]` is a recognized flag (e.g.
  `celeris --help extra`) → prints
  `usage: celeris [file.cel [args...] | --help | --version]` to stderr and
  exits with code 2.
- `--version` output: `celeris 0.1.0`. Help output:

```
celeris 0.1.0 - a small interpreted language (value semantics, copy-on-write)

Usage:
  celeris <file.cel> [args...]   run a Celeris program (extra args available via args())
  celeris              start the interactive REPL
  celeris --version    print the version
```

**Running a file:**

1. Reads the file as UTF-8 text via `fs::read_to_string`. Read failure (missing
   file, invalid UTF-8, permission): prints
   `Error: cannot read 'PATH': OS_ERROR` to stderr, exit code 1.
2. Lexes and parses. Lex/parse error: prints `PATH: line:col: MESSAGE` to
   stderr, exit code 1.
3. Creates a fresh interpreter, sets script args to `args[2..]`, executes the
   program. Success exit code 0. Runtime error: prints `Error: MESSAGE` to
   stderr (runtime message includes `line N: ` when line > 0), exit code 1.
   Expression statement results are discarded (nothing printed except via
   `print`). `exit(code)` terminates immediately with `code`.

### 9.2 REPL

Started when `celeris` is run with no arguments.

- Prints banner:
  `celeris 0.1.0 - type 'exit' to quit, multi-line blocks are joined automatically`.
- Prompts `celeris> `; continuation prompt is `... `.
- Reads lines from stdin. If stdin reaches EOF (`read_line` returns 0), prints
  a newline and exits 0.
- Empty/whitespace-only buffered input is cleared and re-prompted.
- A line whose trimmed buffer is exactly `exit` or `quit` exits the REPL
  with code 0 (checked before parsing; case-sensitive).
- The accumulated buffer is attempted to be lexed/parsed as a complete program:
  - **Parse/lex success:** clears buffer, resets prompt, executes the
    statements via `run_repl` on the persistent interpreter. If the result is
    `Some(value)` and the value is not `none`, prints `value.repr()`
    (top-level strings therefore appear quoted). Runtime errors print
    `Error: MESSAGE` to stderr and the REPL continues.
  - **Error flagged as end-of-input (`is_eof`)** (e.g. unclosed brace/paren,
    trailing binary operator expecting an operand, unterminated multi-line
    block comment or string at EOF): keeps the buffer and switches prompt to
    `... ` so the next line is appended. (Lex/parse error position includes
    the newline consumed; the buffer remains.)
  - **Any other lex/parse error:** clears the buffer, resets prompt, prints
    `Error: MESSAGE` to stderr, and continues.
- **REPL execution result (`run_repl`):** statements execute in order against
  the same interpreter, so globals and function definitions persist across
  inputs. It tracks the value of expression statements: whenever a statement
  is `Expr`, it evaluates it and sets the trailing result to that value;
  whenever a statement is not `Expr`, it resets the trailing result to `none`.
  Thus only a final expression statement produces displayed output (and only
  if its value is not `none`). Empty input produces no output.
- Flow-control errors at top level in the REPL (`break`, `continue`,
  `return` outside their valid context) produce runtime errors just like file
  mode, using the statement's line number.
- Each REPL input runs through `parse_source_full`, which preserves the
  `is_eof` flag from lexer/parser errors to drive multi-line joining.

---

## 10. Error Reference

### 10.1 Error formats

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

### 10.2 Lexical errors

- `unexpected character 'CH' (use 'not' for negation, '!=' still works)` for lone `!`
- `unexpected character '&' (use the word 'and')`
- `unexpected character '|' (use the word 'or')`
- `unexpected character 'CH'` for any other unknown char
- `unknown escape sequence '\X'`
- `unterminated string (newline in string)`
- `unterminated string` (EOF; `is_eof = true`)
- `unterminated block comment` (EOF; `is_eof = true`, reported at opening position)

### 10.3 Parse errors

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
- `expected loop variable after 'for', found ...`
- `invalid loop pattern (expected a name or [names])`
- `invalid assignment target` (target not Var/Index/Get, or list literal with
  non-`=` operator, or list literal containing non-pattern items; parse error
  line = assignment operator line, col 1 in error object)
- `expected name after '.', found ...`
- `expected expression, found ...`
- Parse errors are flagged `is_eof` when the offending/found token is `Eof`.

### 10.4 Runtime error catalogue

**Variables / calls / flow**

- `undefined variable 'NAME'`
- `cannot call value of type TYPE (SHORT)`
- `function 'NAME' expects N argument(s), got M`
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
- `right side of 'in' must be a list, map or string, got TYPE`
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
- `cannot index REPR (type TYPE)`
- `key not found: REPR` (missing intermediate map key)
- `key not found: "NAME"` (missing intermediate attribute key)
- `cannot access '.NAME' on TYPE`
- `index out of bounds` (intermediate descent)
- `index out of bounds: I (length LEN)` (final list assignment)
- `strings are immutable: cannot assign to a string index`
- `cannot assign index on REPR (type TYPE)`
- `cannot assign '.NAME' on TYPE`

**Methods**

- `TYPE has no method 'NAME'` (non-container receiver, or function/bool/number/none)
- `list has no method 'NAME'` / `map has no method 'NAME'` / `string has no method 'NAME'`
- `NAME() expects ARITY argument(s), got N`
- sort-specific:
  - `sort() must be called on a list, got TYPE`
  - `sort() keys must be all numbers or all strings`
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

**Builtins**

- `length() of REPR (type TYPE)`
- `cannot convert TYPE to integer` / `invalid integer: "TEXT"`
- `cannot convert TYPE to float` / `invalid float: "TEXT"`
- `abs() argument must be a number, got TYPE`
- `min() expects at least 1 argument, got 0` / `max() expects at least 1 argument, got 0`
- `cannot compare ...` from min/max
- `enumerate() expects a list, string or map, got TYPE`
- `range() argument must be an integer` / `range() argument must be a number, got TYPE`
- `range() step must not be zero`
- `range() is too large`
- `input() failed: OS_ERROR`
- `exit() argument must be an integer` / `exit() argument must be a number, got TYPE`
- `NAME() expects ARITY argument(s), got N` for all fixed-arity builtins

---

## 11. Features Not Present (Grammar/Semantics Gaps)

For completeness, the following are intentionally absent from Celeris 0.1.0 and
should be treated as syntax errors or unsupported operations:

- No `const`/`let`/`var` declarations; variables are created by assignment.
- No block scope for `if`/`while`/`for` bodies (only function frames and
  globals exist).
- No `for` C-style loops, `for … else`, `while … else`, or `loop`; no
  `break`/`continue` labels.
- No `do`/`switch`/`match`, no ternary `?:`, no `elif` (use `else if`).
- No `class`, `struct`, `enum`, `interface`, `trait`, inheritance, or `this`/`self`.
- No exceptions (`try`/`catch`/`throw`/`finally`), no `assert`.
- No modules/imports/packages/namespaces; every program is a single file.
- No user-defined operators, no operator overloading, no index/slice assignment
  beyond the forms specified, no slice expression as assignment target.
- No multiple assignment targets (`a = b = 1`) and assignment is not an
  expression; no chained assignment.
- No keyword arguments, default parameters, variadic functions, destructuring
  parameters, or destructuring in `for` beyond list patterns of names.
- No `&&`, `||`, `!` (use `and`, `or`, `not`; `!=` is allowed).
- No unary plus, no bitwise operators, no floor division `//` (it is a
  comment), no compound floor/mod variations.
- No string interpolation, format strings, raw strings, triple-quoted strings,
  character literal type (strings of length 1 are used), or escape `\uXXXX`
  (only the seven escapes listed).
- No numeric literals with underscores, hex/binary/octal, leading sign,
  `inf`, or `nan` literals; no integer type distinct from `f64`.
- No `null`/`nil`/`undefined` (use `none`); no truthy/falsy coercion of
  strings/numbers beyond the truthiness rule in §4.2.
- No map/set comprehensions, generators, decorators, macros, or metaprogramming.
- No garbage collector, weak references, or cyclic data structures (values are
  acyclic due to by-value capture and `Rc` copy-on-write).
- No standard-library modules beyond the builtins and methods listed above
  (no file I/O, no math module, no regex, no JSON, no random, no environment
  access, no sleep, no user input line editing, no process spawning).
