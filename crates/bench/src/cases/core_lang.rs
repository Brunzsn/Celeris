use super::{ScriptCase, case};

pub fn cases() -> Vec<ScriptCase> {
    vec![
        // ---- literals ----------------------------------------------------
        case("lang_literals", "int", r#"
function run() {
  s = 0
  for i in range(20000) {
    x = 123456789
    s += 1
  }
  return s
}
run()
"#),
        case("lang_literals", "float", r#"
function run() {
  s = 0
  for i in range(20000) {
    x = 3.141592653589793
    s += 1
  }
  return s
}
run()
"#),
        case("lang_literals", "string", r#"
function run() {
  s = 0
  for i in range(20000) {
    x = "abcdefghij"
    s += 1
  }
  return s
}
run()
"#),
        case("lang_literals", "bytes", r#"
function run() {
  s = 0
  for i in range(10000) {
    x = b"abcdef\x00\xff"
    s += 1
  }
  return s
}
run()
"#),
        case("lang_literals", "list", r#"
function run() {
  s = 0
  for i in range(5000) {
    x = [1, 2, 3, 4, 5, 6, 7, 8]
    s += 1
  }
  return s
}
run()
"#),
        case("lang_literals", "map", r#"
function run() {
  s = 0
  for i in range(3000) {
    x = {"a": 1, "b": 2, "c": 3, "d": 4}
    s += 1
  }
  return s
}
run()
"#),
        case("lang_literals", "bool_none", r#"
function run() {
  s = 0
  for i in range(20000) {
    a = true
    b = false
    c = none
    s += 1
  }
  return s
}
run()
"#),

        // ---- arithmetic --------------------------------------------------
        case("lang_arith", "int_add", r#"
function run() {
  s = 0
  for i in range(20000) {
    s = s + 1
  }
  return s
}
run()
"#),
        case("lang_arith", "int_sub", r#"
function run() {
  s = 1000000
  for i in range(20000) {
    s = s - 1
  }
  return s
}
run()
"#),
        case("lang_arith", "int_mul", r#"
function run() {
  x = 1234
  s = 0
  for i in range(20000) {
    s = x * 3
  }
  return s
}
run()
"#),
        case("lang_arith", "int_div_float", r#"
function run() {
  x = 12345
  y = 7
  s = 0.0
  for i in range(20000) {
    s = x / y
  }
  return s
}
run()
"#),
        case("lang_arith", "int_mod", r#"
function run() {
  s = 1000000
  for i in range(20000) {
    s = s % 997
  }
  return s
}
run()
"#),
        case("lang_arith", "int_pow", r#"
function run() {
  x = 3
  s = 0
  for i in range(10000) {
    s = x ** 3
  }
  return s
}
run()
"#),
        case("lang_arith", "float_add", r#"
function run() {
  s = 0.5
  for i in range(20000) {
    s = s + 1.25
  }
  return s
}
run()
"#),
        case("lang_arith", "float_mul", r#"
function run() {
  x = 1.5
  s = 0.0
  for i in range(20000) {
    s = x * 2.25
  }
  return s
}
run()
"#),
        case("lang_arith", "float_div", r#"
function run() {
  x = 12345.5
  s = 0.0
  for i in range(20000) {
    s = x / 7.25
  }
  return s
}
run()
"#),
        case("lang_arith", "float_mod", r#"
function run() {
  x = 12345.5
  s = 0.0
  for i in range(20000) {
    s = x % 7.5
  }
  return s
}
run()
"#),
        case("lang_arith", "mixed_int_float", r#"
function run() {
  s = 0.0
  for i in range(20000) {
    s = i + 0.5
  }
  return s
}
run()
"#),
        case("lang_arith", "unary_minus", r#"
function run() {
  s = 0
  for i in range(20000) {
    s = -i
  }
  return s
}
run()
"#),
        case("lang_arith", "compound_assign", r#"
function run() {
  a = 1
  b = 100000
  c = 2.0
  d = 100000
  e = 3
  f = 100000
  for i in range(10000) {
    a += 3
    b -= 1
    c *= 1.0001
    d /= 2
    e **= 2
    f %= 997
    if e > 1000 { e = 3 }
  }
  return a + b + d + f
}
run()
"#),

        // ---- bitwise -----------------------------------------------------
        case("lang_bitwise", "and", r#"
function run() {
  x = 1234567
  s = 0
  for i in range(20000) {
    s = x & 255
  }
  return s
}
run()
"#),
        case("lang_bitwise", "or", r#"
function run() {
  x = 1234567
  s = 0
  for i in range(20000) {
    s = x | 255
  }
  return s
}
run()
"#),
        case("lang_bitwise", "xor", r#"
function run() {
  x = 1234567
  s = 0
  for i in range(20000) {
    s = x ^ 255
  }
  return s
}
run()
"#),
        case("lang_bitwise", "not", r#"
function run() {
  s = 0
  for i in range(20000) {
    s = ~i
  }
  return s
}
run()
"#),
        case("lang_bitwise", "shl", r#"
function run() {
  x = 12345
  s = 0
  for i in range(20000) {
    s = x << 3
  }
  return s
}
run()
"#),
        case("lang_bitwise", "shr", r#"
function run() {
  x = 1234567
  s = 0
  for i in range(20000) {
    s = x >> 3
  }
  return s
}
run()
"#),

        // ---- comparisons -------------------------------------------------
        case("lang_cmp", "int_eq", r#"
function run() {
  a = 12345
  s = 0
  for i in range(20000) {
    if a == 12345 { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_cmp", "int_lt", r#"
function run() {
  s = 0
  for i in range(20000) {
    if i < 10000 { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_cmp", "float_eq", r#"
function run() {
  a = 1.5
  s = 0
  for i in range(20000) {
    if a == 1.5 { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_cmp", "mixed_eq", r#"
function run() {
  a = 5
  f = 5.0
  s = 0
  for i in range(20000) {
    if a == f { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_cmp", "string_eq", r#"
function run() {
  a = "hello world"
  s = 0
  for i in range(20000) {
    if a == "hello world" { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_cmp", "string_lt", r#"
function run() {
  s = 0
  for i in range(20000) {
    if "abc" < "abd" { s += 1 }
  }
  return s
}
run()
"#),

        // ---- logic / truthiness -----------------------------------------
        case("lang_logic", "and", r#"
function run() {
  s = 0
  for i in range(20000) {
    if i < 10000 and i >= 0 { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_logic", "and_short_circuit", r#"
function run() {
  s = 0
  for i in range(20000) {
    if i < 0 and (1 / 0) > 0 { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_logic", "or_short_circuit", r#"
function run() {
  s = 0
  for i in range(20000) {
    if i >= 0 or (1 / 0) > 0 { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_logic", "not", r#"
function run() {
  s = 0
  for i in range(20000) {
    if not false { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_logic", "truthy_zero", r#"
function run() {
  s = 0
  for i in range(20000) {
    x = 0
    if x { s += 1 }
  }
  return s
}
run()
"#),

        // ---- variables / scoping ----------------------------------------
        case("lang_vars", "local_read_write", r#"
function run() {
  x = 0
  for i in range(20000) {
    x += 1
  }
  return x
}
run()
"#),
        case("lang_vars", "many_locals", r#"
function run() {
  a0 = 0
  a1 = 1
  a2 = 2
  a3 = 3
  a4 = 4
  a5 = 5
  a6 = 6
  a7 = 7
  a8 = 8
  a9 = 9
  s = 0
  for i in range(10000) {
    s = a0 + a1 + a2 + a3 + a4 + a5 + a6 + a7 + a8 + a9
  }
  return s
}
run()
"#),
        case("lang_vars", "global_read", r#"
G = 7
function run() {
  s = 0
  for i in range(20000) {
    s += G
  }
  return s
}
run()
"#),
        case("lang_vars", "global_write", r#"
G = 0
for i in range(20000) {
  G += 1
}
"#),
        case("lang_vars", "destructure_assign", r#"
function run() {
  s = 0
  for i in range(10000) {
    [a, [b, c]] = [i, [i + 1, i + 2]]
    s += a + b + c
  }
  return s
}
run()
"#),
        case("lang_vars", "shadow_builtin", r#"
function run() {
  length = 5
  s = 0
  for i in range(10000) {
    s += length
  }
  return s
}
run()
"#),
        case("lang_vars", "local_array", r#"
function run() {
  xs = [1, 2, 3, 4, 5, 6, 7, 8]
  s = 0
  for i in range(20000) {
    s += xs[i % 8]
  }
  return s
}
run()
"#),

        // ---- control flow ------------------------------------------------
        case("lang_control", "while", r#"
function run() {
  i = 0
  s = 0
  while i < 20000 {
    s += i
    i += 1
  }
  return s
}
run()
"#),
        case("lang_control", "for_range", r#"
function run() {
  s = 0
  for i in range(20000) {
    s += i
  }
  return s
}
run()
"#),
        case("lang_control", "for_list", r#"
function run() {
  xs = range(2000)
  s = 0
  for r in range(5) {
    for x in xs {
      s += x
    }
  }
  return s
}
run()
"#),
        case("lang_control", "for_map", r#"
function run() {
  m = {}
  for i in range(64) {
    m[i] = i
  }
  s = 0
  for r in range(100) {
    for k in m {
      s += k
    }
  }
  return s
}
run()
"#),
        case("lang_control", "for_string", r#"
function run() {
  text = "abcdefghijklmnopqrstuvwxyz"
  s = 0
  for r in range(200) {
    for ch in text {
      s += 1
    }
  }
  return s
}
run()
"#),
        case("lang_control", "for_bytes", r#"
function run() {
  data = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for r in range(200) {
    for byte in data {
      s += byte
    }
  }
  return s
}
run()
"#),
        case("lang_control", "for_destructure", r#"
function run() {
  pairs = []
  for i in range(32) {
    pairs.append([i, i * 2])
  }
  s = 0
  for r in range(100) {
    for [a, b] in pairs {
      s += a + b
    }
  }
  return s
}
run()
"#),
        case("lang_control", "if_chain", r#"
function run() {
  s = 0
  for i in range(20000) {
    if i % 3 == 0 { s += 1 } elif i % 3 == 1 { s += 2 } else { s += 3 }
  }
  return s
}
run()
"#),
        case("lang_control", "if_expr", r#"
function run() {
  s = 0
  for i in range(20000) {
    s += if i % 2 == 0 { 1 } else { 2 }
  }
  return s
}
run()
"#),
        case("lang_control", "break_continue", r#"
function run() {
  total = 0
  for r in range(100) {
    for i in range(500) {
      if i % 2 == 0 { continue }
      if i > 300 { break }
      total += i
    }
  }
  return total
}
run()
"#),
        case("lang_control", "nested_loops", r#"
function run() {
  s = 0
  for i in range(200) {
    for j in range(100) {
      s += j
    }
  }
  return s
}
run()
"#),
        case("lang_control", "early_return", r#"
function classify(x) {
  if x < 0 { return -1 }
  if x == 0 { return 0 }
  return 1
}
function run() {
  s = 0
  for i in range(10000) {
    s += classify(i % 3 - 1)
  }
  return s
}
run()
"#),
        case("lang_control", "empty_loop", r#"
function run() {
  s = 0
  for i in range(20000) {
    s += 1
  }
  return s
}
run()
"#),

        // ---- function calls ----------------------------------------------
        case("lang_calls", "direct_small", r#"
function inc(x) {
  return x + 1
}
function run() {
  s = 0
  for i in range(10000) {
    s = inc(s)
  }
  return s
}
run()
"#),
        case("lang_calls", "direct_four_args", r#"
function add4(a, b, c, d) {
  return a + b + c + d
}
function run() {
  s = 0
  for i in range(10000) {
    s = add4(s, 1, 2, 3)
  }
  return s
}
run()
"#),
        case("lang_calls", "recursion_fib", r#"
function fib(n) {
  if n <= 1 { return n }
  return fib(n - 1) + fib(n - 2)
}
function run() {
  s = 0
  for i in range(3) {
    s += fib(18)
  }
  return s
}
run()
"#),
        case("lang_calls", "mutual_recursion", r#"
function even(n) {
  if n == 0 { return true }
  return odd(n - 1)
}
function odd(n) {
  if n == 0 { return false }
  return even(n - 1)
}
function run() {
  s = 0
  for i in range(20) {
    if even(200) { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_calls", "default_omitted", r#"
function f(a, b = 2, c = 3) {
  return a + b + c
}
function run() {
  s = 0
  for i in range(10000) {
    s += f(i)
  }
  return s
}
run()
"#),
        case("lang_calls", "default_provided", r#"
function f(a, b = 2, c = 3) {
  return a + b + c
}
function run() {
  s = 0
  for i in range(10000) {
    s += f(i, 4, 5)
  }
  return s
}
run()
"#),
        case("lang_calls", "keyword_args", r#"
function f(a, b = 2, c = 3) {
  return a + b + c
}
function run() {
  s = 0
  for i in range(10000) {
    s += f(c=9, a=i)
  }
  return s
}
run()
"#),
        case("lang_calls", "mixed_args_keyword", r#"
function f(a, b = 2, c = 3) {
  return a + b + c
}
function run() {
  s = 0
  for i in range(10000) {
    s += f(i, c=9)
  }
  return s
}
run()
"#),
        case("lang_calls", "function_expression", r#"
function run() {
  fact = function f(n) {
    if n <= 1 { return 1 }
    return n * f(n - 1)
  }
  s = 0
  for i in range(500) {
    s += fact(12)
  }
  return s
}
run()
"#),
        case("lang_calls", "arrow_lambda", r#"
function apply(f, x) {
  return f(x)
}
function run() {
  double = x => x * 2
  s = 0
  for i in range(10000) {
    s += apply(double, i)
  }
  return s
}
run()
"#),
        case("lang_calls", "arrow_two_params", r#"
function run() {
  add = (a, b) => a + b
  s = 0
  for i in range(10000) {
    s = add(s, i)
  }
  return s
}
run()
"#),
        case("lang_calls", "higher_order", r#"
function apply(f, x) {
  return f(x)
}
function run() {
  g = x => x + 1
  s = 0
  for i in range(10000) {
    s += apply(g, i)
  }
  return s
}
run()
"#),
        case("lang_calls", "builtin_value", r#"
function run() {
  f = abs
  s = 0
  for i in range(10000) {
    s += f(-i)
  }
  return s
}
run()
"#),
        case("lang_calls", "method_list_length", r#"
function run() {
  xs = [1, 2, 3, 4]
  s = 0
  for i in range(10000) {
    s += xs.length()
  }
  return s
}
run()
"#),
        case("lang_calls", "method_string_length", r#"
function run() {
  text = "hello world"
  s = 0
  for i in range(10000) {
    s += text.length()
  }
  return s
}
run()
"#),
        case("lang_calls", "method_map_get", r#"
function run() {
  m = {"a": 1, "b": 2, "c": 3}
  s = 0
  for i in range(10000) {
    s += m.get("b")
  }
  return s
}
run()
"#),
        case("lang_calls", "method_bytes_length", r#"
function run() {
  data = b"hello world"
  s = 0
  for i in range(10000) {
    s += data.length()
  }
  return s
}
run()
"#),
        case("lang_calls", "noop_none", r#"
function noop() {
}
function run() {
  s = 0
  for i in range(10000) {
    noop()
    s += 1
  }
  return s
}
run()
"#),

        // ---- closures ----------------------------------------------------
        case("lang_closures", "captured_read", r#"
function run() {
  x = 7
  f = function(n) {
    s = 0
    for i in range(n) {
      s += x
    }
    return s
  }
  return f(20000)
}
run()
"#),
        case("lang_closures", "captured_multi_read", r#"
function make(a, b, c, d) {
  return function() {
    return a + b + c + d
  }
}
function run() {
  f = make(1, 2, 3, 4)
  s = 0
  for i in range(10000) {
    s += f()
  }
  return s
}
run()
"#),
        case("lang_closures", "closure_call", r#"
function make(k) {
  return x => x + k
}
function run() {
  f = make(3)
  s = 0
  for i in range(10000) {
    s += f(i)
  }
  return s
}
run()
"#),
        case("lang_closures", "closure_create", r#"
function run() {
  k = 5
  s = 0
  for i in range(5000) {
    f = x => x + k
    s += 1
  }
  return s
}
run()
"#),
        case("lang_closures", "snapshot_semantics", r#"
function run() {
  x = 1
  f = () => x
  x = 2
  s = 0
  for i in range(10000) {
    s += f()
  }
  return s
}
run()
"#),
        case("lang_closures", "nested_depth", r#"
function make1(a) {
  return function(b) {
    return function(c) {
      return a + b + c
    }
  }
}
function run() {
  f = make1(1)(2)
  s = 0
  for i in range(10000) {
    s += f(3)
  }
  return s
}
run()
"#),
    ]
}
