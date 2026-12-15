use super::{ScriptCase, case, project_case};

pub fn cases() -> Vec<ScriptCase> {
    vec![
        // ---- exceptions --------------------------------------------------
        case("lang_exceptions", "try_normal", r#"
function run() {
  s = 0
  for i in range(5000) {
    try {
      s += 1
    } catch e {
      s += 100
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "try_finally_normal", r#"
function run() {
  s = 0
  for i in range(5000) {
    try {
      s += 1
    } finally {
      s += 2
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "throw_catch_string", r#"
function run() {
  s = 0
  for i in range(1000) {
    try {
      throw "boom"
    } catch e {
      s += length(e.message)
      s += length(e.kind)
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "throw_catch_rethrow", r#"
function run() {
  s = 0
  for i in range(500) {
    try {
      try {
        throw "boom"
      } catch e {
        throw e
      }
    } catch e2 {
      s += length(e2.message)
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "div_zero_catch", r#"
function run() {
  s = 0
  for i in range(1000) {
    try {
      x = 1 / 0
      s += x
    } catch e {
      s += 1
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "index_error_catch", r#"
function run() {
  s = 0
  for i in range(1000) {
    try {
      x = [1, 2][5]
      s += x
    } catch e {
      s += 1
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "call_error_catch", r#"
function bad(x) {
  return x + "a"
}
function run() {
  s = 0
  for i in range(500) {
    try {
      s += bad(i)
    } catch e {
      s += 1
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "return_through_finally", r#"
function f(x) {
  try {
    if x > 0 { return x }
    return 0
  } finally {
    t = 1
  }
}
function run() {
  s = 0
  for i in range(5000) {
    s += f(i % 2)
  }
  return s
}
run()
"#),
        case("lang_exceptions", "break_continue_finally", r#"
function run() {
  s = 0
  for r in range(100) {
    for i in range(200) {
      try {
        if i % 2 == 0 { continue }
        if i > 100 { break }
        s += 1
      } finally {
        s += 2
      }
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "uninitialized_local_catch", r#"
function f() {
  x = y
  y = 1
}
function run() {
  s = 0
  for i in range(1000) {
    try {
      f()
    } catch e {
      s += 1
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "no_match_catch", r#"
function run() {
  s = 0
  for i in range(1000) {
    try {
      r = match 99 {
        1 => 1
      }
    } catch e {
      s += 1
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "error_value_ops", r#"
function run() {
  s = 0
  for i in range(1000) {
    try {
      throw "hello"
    } catch e {
      if type(e) == "error" { s += 1 }
      s += length(string(e))
      s += length(e.kind)
      s += length(e.message)
    }
  }
  return s
}
run()
"#),
        case("lang_exceptions", "nested_try", r#"
function run() {
  s = 0
  for i in range(500) {
    try {
      try {
        throw "inner"
      } catch e {
        s += 1
        throw e
      }
    } catch e2 {
      s += 2
    } finally {
      s += 4
    }
  }
  return s
}
run()
"#),

        // ---- builtins ----------------------------------------------------
        case("lang_builtins", "length_list", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(20000) {
    s += length(xs)
  }
  return s
}
run()
"#),
        case("lang_builtins", "length_map", r#"
function run() {
  m = {}
  for i in range(64) {
    m[i] = i
  }
  s = 0
  for i in range(20000) {
    s += length(m)
  }
  return s
}
run()
"#),
        case("lang_builtins", "length_string", r#"
function run() {
  s = "abcdefghijklmnopqrstuvwxyz"
  n = 0
  for i in range(20000) {
    n += length(s)
  }
  return n
}
run()
"#),
        case("lang_builtins", "length_bytes", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  n = 0
  for i in range(20000) {
    n += length(b)
  }
  return n
}
run()
"#),
        case("lang_builtins", "type", r#"
function run() {
  values = [none, true, 1, 1.5, "x", b"x", [], {}]
  s = 0
  for r in range(1000) {
    for v in values {
      s += length(type(v))
    }
  }
  return s
}
run()
"#),
        case("lang_builtins", "string_number", r#"
function run() {
  s = 0
  for i in range(5000) {
    t = string(1234567)
    u = string(3.14159)
    s += length(t) + length(u)
  }
  return s
}
run()
"#),
        case("lang_builtins", "string_container", r#"
function run() {
  v = [1, 2, 3, 4]
  m = {"a": 1, "b": 2}
  s = 0
  for i in range(1000) {
    s += length(string(v))
    s += length(string(m))
  }
  return s
}
run()
"#),
        case("lang_builtins", "bytes_conversion", r#"
function run() {
  s = 0
  for i in range(3000) {
    a = bytes("hello world")
    b = bytes([1, 2, 3, 4])
    s += length(a) + length(b)
  }
  return s
}
run()
"#),
        case("lang_builtins", "integer_float", r#"
function run() {
  s = 0
  for i in range(10000) {
    s += integer(1234.9)
  }
  return s
}
run()
"#),
        case("lang_builtins", "integer_string", r#"
function run() {
  s = 0
  for i in range(5000) {
    s += integer("12345")
  }
  return s
}
run()
"#),
        case("lang_builtins", "float_int", r#"
function run() {
  s = 0.0
  for i in range(10000) {
    s += float(1234)
  }
  return s
}
run()
"#),
        case("lang_builtins", "float_string", r#"
function run() {
  s = 0.0
  for i in range(5000) {
    s += float("1.5")
  }
  return s
}
run()
"#),
        case("lang_builtins", "boolean", r#"
function run() {
  s = 0
  for i in range(20000) {
    if boolean(0) { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_builtins", "abs_int", r#"
function run() {
  s = 0
  for i in range(10000) {
    s += abs(-i)
  }
  return s
}
run()
"#),
        case("lang_builtins", "abs_float", r#"
function run() {
  s = 0.0
  for i in range(10000) {
    s += abs(-1.5)
  }
  return s
}
run()
"#),
        case("lang_builtins", "min_max", r#"
function run() {
  s = 0
  for i in range(10000) {
    s += min(5, 2, 9, 1)
    s += max(5, 2, 9, 1)
  }
  return s
}
run()
"#),
        case("lang_builtins", "enumerate_list", r#"
function run() {
  xs = range(32)
  s = 0
  for r in range(500) {
    pairs = enumerate(xs)
    s += length(pairs)
  }
  return s
}
run()
"#),
        case("lang_builtins", "enumerate_string", r#"
function run() {
  s = 0
  for r in range(500) {
    pairs = enumerate("abcdefghij")
    s += length(pairs)
  }
  return s
}
run()
"#),
        case("lang_builtins", "enumerate_map", r#"
function run() {
  m = {}
  for i in range(16) {
    m[i] = i
  }
  s = 0
  for r in range(500) {
    pairs = enumerate(m)
    s += length(pairs)
  }
  return s
}
run()
"#),
        case("lang_builtins", "enumerate_bytes", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz012345"
  s = 0
  for r in range(1000) {
    pairs = enumerate(b)
    s += length(pairs)
  }
  return s
}
run()
"#),
        case("lang_builtins", "range_one_arg", r#"
function run() {
  s = 0
  for r in range(500) {
    xs = range(512)
    s += length(xs)
  }
  return s
}
run()
"#),
        case("lang_builtins", "range_step", r#"
function run() {
  s = 0
  for r in range(1000) {
    xs = range(0, 512, 2)
    s += length(xs)
  }
  return s
}
run()
"#),
        case("lang_builtins", "now", r#"
function run() {
  s = 0.0
  for i in range(5000) {
    s += now()
  }
  return s
}
run()
"#),
        case("lang_builtins", "args", r#"
function run() {
  s = 0
  for i in range(5000) {
    a = args()
    s += length(a)
  }
  return s
}
run()
"#),
        case("lang_builtins", "input_empty", r#"
function run() {
  s = 0
  for i in range(1000) {
    t = input()
    s += length(t)
  }
  return s
}
run()
"#),
        case("lang_builtins", "print_sink", r#"
function run() {
  for i in range(1000) {
    print("x", i)
  }
  return 0
}
run()
"#),

        // ---- std.math ----------------------------------------------------
        case("lang_math", "idiv", r#"
from std.math import idiv
function run() {
  s = 0
  for i in range(10000) {
    s += idiv(i + 1, 3)
  }
  return s
}
run()
"#),
        case("lang_math", "divmod", r#"
from std.math import divmod
function run() {
  s = 0
  for i in range(10000) {
    pair = divmod(i + 1, 3)
    s += pair[0] + pair[1]
  }
  return s
}
run()
"#),
        case("lang_math", "floor", r#"
from std.math import floor
function run() {
  s = 0.0
  for i in range(10000) {
    s += floor(i + 0.5)
  }
  return s
}
run()
"#),
        case("lang_math", "ceil", r#"
from std.math import ceil
function run() {
  s = 0.0
  for i in range(10000) {
    s += ceil(i + 0.5)
  }
  return s
}
run()
"#),
        case("lang_math", "round", r#"
from std.math import round
function run() {
  s = 0.0
  for i in range(10000) {
    s += round(i + 0.5)
  }
  return s
}
run()
"#),
        case("lang_math", "constants", r#"
from std.math import pi, e
function run() {
  s = 0.0
  for i in range(20000) {
    s = pi + e
  }
  return s
}
run()
"#),

        // ---- std.json ----------------------------------------------------
        case("lang_json", "parse_small", r#"
from std.json import parse
function run() {
  text = '{"a": 1, "b": [true, false, null], "c": "text"}'
  s = 0
  for i in range(1000) {
    v = parse(text)
    s += v["a"]
  }
  return s
}
run()
"#),
        case("lang_json", "parse_medium", r#"
from std.json import parse
function run() {
  text = '[{"id":0,"name":"item0","values":[1,2,3,4]},{"id":1,"name":"item1","values":[5,6,7,8]},{"id":2,"name":"item2","values":[9,10,11,12]},{"id":3,"name":"item3","values":[13,14,15,16]},{"id":4,"name":"item4","values":[17,18,19,20]},{"id":5,"name":"item5","values":[21,22,23,24]},{"id":6,"name":"item6","values":[25,26,27,28]},{"id":7,"name":"item7","values":[29,30,31,32]}]'
  s = 0
  for i in range(150) {
    v = parse(text)
    s += length(v)
  }
  return s
}
run()
"#),
        case("lang_json", "stringify_small", r#"
from std.json import stringify
function run() {
  v = {"a": 1, "b": [true, false, none], "c": "text"}
  s = 0
  for i in range(1000) {
    text = stringify(v)
    s += length(text)
  }
  return s
}
run()
"#),
        case("lang_json", "stringify_medium", r#"
from std.json import stringify
function run() {
  v = []
  for i in range(32) {
    v.append({"id": i, "name": "item" + string(i), "values": [i, i + 1, i + 2]})
  }
  s = 0
  for i in range(100) {
    text = stringify(v)
    s += length(text)
  }
  return s
}
run()
"#),
        case("lang_json", "roundtrip", r#"
from std.json import parse, stringify
function run() {
  text = '{"a": 1, "b": [true, false, null], "c": "text"}'
  s = 0
  for i in range(500) {
    out = stringify(parse(text))
    s += length(out)
  }
  return s
}
run()
"#),

        // ---- std.cell ----------------------------------------------------
        case("lang_cell", "create_get_set", r#"
from std.cell import cell
function run() {
  c = cell(0)
  for i in range(5000) {
    c.set(c.get() + 1)
  }
  return c.get()
}
run()
"#),
        case("lang_cell", "create_many", r#"
from std.cell import cell
function run() {
  s = 0
  for i in range(2000) {
    c = cell(i)
    s += c.get()
  }
  return s
}
run()
"#),
        case("lang_cell", "closure_state", r#"
from std.cell import cell
function make_counter() {
  c = cell(0)
  return function() {
    c.set(c.get() + 1)
    return c.get()
  }
}
function run() {
  inc = make_counter()
  s = 0
  for i in range(3000) {
    s += inc()
  }
  return s
}
run()
"#),
        case("lang_cell", "cycle_create_and_sweep", r#"
from std.cell import cell
function make_cycle() {
  c = cell(none)
  f = () => c
  c.set(f)
}
for i in range(100) {
  make_cycle()
}
"#),
        case("lang_cell", "copy_identity", r#"
from std.cell import cell
function run() {
  c = cell(1)
  s = 0
  for i in range(5000) {
    d = c.copy()
    d.set(i)
    s += c.get()
  }
  return s
}
run()
"#),
        case("lang_cell", "container_state", r#"
from std.cell import cell
function run() {
  c = cell([1, 2, 3])
  for i in range(1000) {
    xs = c.get()
    xs.append(i)
    c.set(xs)
  }
  return length(c.get())
}
run()
"#),

        // ---- modules -----------------------------------------------------
        project_case("lang_modules", "import_namespace_call", r#"
import util
function run() {
  s = 0
  for i in range(2000) {
    s += util.triple(i)
  }
  return s
}
run()
"#),
        project_case("lang_modules", "from_import_call", r#"
from util import triple
function run() {
  s = 0
  for i in range(2000) {
    s += triple(i)
  }
  return s
}
run()
"#),
        project_case("lang_modules", "alias_import_call", r#"
import util as u
function run() {
  s = 0
  for i in range(2000) {
    s += u.triple(i)
  }
  return s
}
run()
"#),
        project_case("lang_modules", "nested_import_call", r#"
import pkg.ops
function run() {
  s = 0
  for i in range(2000) {
    s += ops.combined(i)
  }
  return s
}
run()
"#),
        project_case("lang_modules", "attribute_read", r#"
import util
function run() {
  s = 0
  for i in range(10000) {
    s += util.factor
  }
  return s
}
run()
"#),
        project_case("lang_modules", "load_only", r#"
import util
x = util.factor
"#),
        project_case("lang_modules", "load_from", r#"
from util import triple
x = triple(2)
"#),

        // ---- host interop ------------------------------------------------
        case("lang_host", "native_fn_call", r#"
import bench.host as h
function run() {
  s = 0
  for i in range(5000) {
    s = h.add(s, i)
  }
  return s
}
run()
"#),
        case("lang_host", "imported_native_fn", r#"
from bench.host import add
function run() {
  s = 0
  for i in range(5000) {
    s = add(s, i)
  }
  return s
}
run()
"#),
        case("lang_host", "host_method_get", r#"
import bench.host as h
c = h.counter(0)
function run() {
  s = 0
  for i in range(10000) {
    s += c.get()
  }
  return s
}
run()
"#),
        case("lang_host", "host_method_add", r#"
import bench.host as h
c = h.counter(0)
function run() {
  s = 0
  for i in range(5000) {
    s += c.add(1)
  }
  return s
}
run()
"#),
        case("lang_host", "host_method_inc", r#"
import bench.host as h
c = h.counter(0)
function run() {
  s = 0
  for i in range(5000) {
    s += c.inc()
  }
  return s
}
run()
"#),
        case("lang_host", "host_property", r#"
import bench.host as h
c = h.counter(0)
function run() {
  s = 0
  for i in range(10000) {
    s += c.value
  }
  return s
}
run()
"#),
        case("lang_host", "host_iterator", r#"
import bench.host as h
function run() {
  s = 0
  for x in h.seq(5000) {
    s += x
  }
  return s
}
run()
"#),
        case("lang_host", "host_callback", r#"
import bench.host as h
function inc(x) {
  return x + 1
}
function run() {
  s = 0
  for i in range(3000) {
    s = h.apply(inc, s)
  }
  return s
}
run()
"#),
        case("lang_host", "host_callback_closure", r#"
import bench.host as h
function run() {
  k = 2
  f = x => x + k
  s = 0
  for i in range(2000) {
    s = h.apply(f, s)
  }
  return s
}
run()
"#),
        case("lang_host", "host_error_catch", r#"
import bench.host as h
function run() {
  s = 0
  for i in range(1000) {
    try {
      h.fail()
    } catch e {
      s += 1
    }
  }
  return s
}
run()
"#),
    ]
}
