use super::{ScriptCase, case};

pub fn cases() -> Vec<ScriptCase> {
    vec![
        // ---- lists -------------------------------------------------------
        case("lang_lists", "create_small", r#"
function run() {
  s = 0
  for i in range(5000) {
    xs = [1, 2, 3, 4]
    s += 1
  }
  return s
}
run()
"#),
        case("lang_lists", "index", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(20000) {
    s += xs[i % 64]
  }
  return s
}
run()
"#),
        case("lang_lists", "negative_index", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(20000) {
    s += xs[-1]
  }
  return s
}
run()
"#),
        case("lang_lists", "get_method", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(10000) {
    s += xs.get(i % 64)
  }
  return s
}
run()
"#),
        case("lang_lists", "length_method", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(20000) {
    s += xs.length()
  }
  return s
}
run()
"#),
        case("lang_lists", "assign_element", r#"
function run() {
  xs = range(64)
  for i in range(10000) {
    xs[i % 64] = i
  }
  return xs[0]
}
run()
"#),
        case("lang_lists", "append", r#"
function run() {
  xs = []
  for i in range(5000) {
    xs.append(i)
  }
  return length(xs)
}
run()
"#),
        case("lang_lists", "push_alias", r#"
function run() {
  xs = []
  for i in range(5000) {
    xs.push(i)
  }
  return length(xs)
}
run()
"#),
        case("lang_lists", "cow_append", r#"
function run() {
  base = range(64)
  s = 0
  for i in range(500) {
    xs = base
    xs.append(i)
    s += length(xs)
  }
  return s
}
run()
"#),
        case("lang_lists", "pop_end", r#"
function run() {
  xs = range(5000)
  s = 0
  for i in range(5000) {
    s += xs.pop()
  }
  return s
}
run()
"#),
        case("lang_lists", "pop_front", r#"
function run() {
  xs = range(1000)
  s = 0
  for i in range(1000) {
    s += xs.pop(0)
  }
  return s
}
run()
"#),
        case("lang_lists", "insert_front", r#"
function run() {
  xs = []
  for i in range(1000) {
    xs.insert(0, i)
  }
  return length(xs)
}
run()
"#),
        case("lang_lists", "remove_search", r#"
function run() {
  xs = range(500)
  for i in range(500) {
    xs.remove(i)
  }
  return length(xs)
}
run()
"#),
        case("lang_lists", "index_search", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(10000) {
    s += xs.index(i % 64)
  }
  return s
}
run()
"#),
        case("lang_lists", "count", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(10000) {
    s += xs.count(i % 64)
  }
  return s
}
run()
"#),
        case("lang_lists", "extend", r#"
function run() {
  base = range(64)
  xs = []
  for i in range(100) {
    xs.extend(base)
  }
  return length(xs)
}
run()
"#),
        case("lang_lists", "clear_recreate", r#"
function run() {
  s = 0
  for i in range(1000) {
    xs = [1, 2, 3, 4, 5, 6, 7, 8]
    xs.clear()
    s += length(xs)
  }
  return s
}
run()
"#),
        case("lang_lists", "contains_in", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(10000) {
    if 63 in xs { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_lists", "contains_in_missing", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(10000) {
    if 100 in xs { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_lists", "slice", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(3000) {
    ys = xs[1:32]
    s += length(ys)
  }
  return s
}
run()
"#),
        case("lang_lists", "slice_step", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(3000) {
    ys = xs[::2]
    s += length(ys)
  }
  return s
}
run()
"#),
        case("lang_lists", "slice_reverse", r#"
function run() {
  xs = range(64)
  s = 0
  for i in range(3000) {
    ys = xs[::-1]
    s += length(ys)
  }
  return s
}
run()
"#),
        case("lang_lists", "concat", r#"
function run() {
  a = range(16)
  b = range(16)
  s = 0
  for i in range(3000) {
    c = a + b
    s += length(c)
  }
  return s
}
run()
"#),
        case("lang_lists", "repeat", r#"
function run() {
  a = [1, 2, 3]
  s = 0
  for i in range(3000) {
    c = a * 8
    s += length(c)
  }
  return s
}
run()
"#),
        case("lang_lists", "equality", r#"
function run() {
  a = range(16)
  b = range(16)
  s = 0
  for i in range(5000) {
    if a == b { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_lists", "copy", r#"
function run() {
  a = range(64)
  s = 0
  for i in range(10000) {
    b = a.copy()
    s += length(b)
  }
  return s
}
run()
"#),
        case("lang_lists", "sort_numbers", r#"
function run() {
  base = []
  seed = 12345
  for i in range(64) {
    seed = (seed * 48271) % 1000003
    base.append(seed)
  }
  for r in range(100) {
    xs = base.copy()
    xs.sort()
  }
  return length(base)
}
run()
"#),
        case("lang_lists", "sort_strings", r#"
function run() {
  base = ["delta", "alpha", "charlie", "bravo", "echo", "foxtrot", "golf", "hotel", "india", "juliet", "kilo", "lima", "mike", "november", "oscar", "papa"]
  for r in range(100) {
    xs = base.copy()
    xs.sort()
  }
  return length(base)
}
run()
"#),
        case("lang_lists", "sort_key", r#"
function run() {
  base = []
  seed = 12345
  for i in range(32) {
    seed = (seed * 48271) % 1000003
    base.append(seed)
  }
  for r in range(40) {
    xs = base.copy()
    xs.sort(x => -x)
  }
  return length(base)
}
run()
"#),
        case("lang_lists", "nested_cow_write", r#"
function run() {
  row = range(16)
  grid = [row, row, row, row]
  for i in range(500) {
    grid[i % 4][i % 16] = i
  }
  return grid[0][0]
}
run()
"#),

        // ---- maps --------------------------------------------------------
        case("lang_maps", "literal_create", r#"
function run() {
  s = 0
  for i in range(3000) {
    m = {"a": 1, "b": 2, "c": 3, "d": 4}
    s += 1
  }
  return s
}
run()
"#),
        case("lang_maps", "index_get_8", r#"
function run() {
  m = {0: 10, 1: 11, 2: 12, 3: 13, 4: 14, 5: 15, 6: 16, 7: 17}
  s = 0
  for i in range(20000) {
    s += m[i % 8]
  }
  return s
}
run()
"#),
        case("lang_maps", "get_method_8", r#"
function run() {
  m = {0: 10, 1: 11, 2: 12, 3: 13, 4: 14, 5: 15, 6: 16, 7: 17}
  s = 0
  for i in range(10000) {
    s += m.get(i % 8)
  }
  return s
}
run()
"#),
        case("lang_maps", "get_default", r#"
function run() {
  m = {0: 10, 1: 11, 2: 12, 3: 13}
  s = 0
  for i in range(10000) {
    s += m.get(i % 8, 0)
  }
  return s
}
run()
"#),
        case("lang_maps", "index_set_new", r#"
function run() {
  m = {}
  for i in range(500) {
    m[i] = i
  }
  return m[499]
}
run()
"#),
        case("lang_maps", "index_set_existing", r#"
function run() {
  m = {}
  for i in range(64) {
    m[i] = i
  }
  for i in range(5000) {
    m[i % 64] = i
  }
  return m[0]
}
run()
"#),
        case("lang_maps", "set_method", r#"
function run() {
  m = {}
  for i in range(64) {
    m[i] = i
  }
  for i in range(2000) {
    m.set(i % 64, i)
  }
  return m[0]
}
run()
"#),
        case("lang_maps", "lookup_16", r#"
function run() {
  m = {}
  for i in range(16) {
    m[i] = i * 2
  }
  s = 0
  for i in range(10000) {
    s += m[i % 16]
  }
  return s
}
run()
"#),
        case("lang_maps", "lookup_256", r#"
function run() {
  m = {}
  for i in range(256) {
    m[i] = i * 2
  }
  s = 0
  for i in range(2000) {
    s += m[i % 256]
  }
  return s
}
run()
"#),
        case("lang_maps", "lookup_64_string", r#"
function run() {
  keys = []
  m = {}
  for i in range(64) {
    key = "k" + string(i)
    keys.append(key)
    m[key] = i
  }
  s = 0
  for i in range(2000) {
    key = keys[i % 64]
    s += m[key]
  }
  return s
}
run()
"#),
        case("lang_maps", "contains", r#"
function run() {
  m = {}
  for i in range(64) {
    m[i] = i
  }
  s = 0
  for i in range(10000) {
    if m.contains(i % 64) { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_maps", "has_alias", r#"
function run() {
  m = {}
  for i in range(64) {
    m[i] = i
  }
  s = 0
  for i in range(10000) {
    if m.has(i % 64) { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_maps", "copy", r#"
function run() {
  m = {}
  for i in range(16) {
    m[i] = i
  }
  s = 0
  for i in range(5000) {
    c = m.copy()
    s += length(c)
  }
  return s
}
run()
"#),
        case("lang_maps", "keys", r#"
function run() {
  m = {}
  for i in range(64) {
    m[i] = i
  }
  s = 0
  for i in range(1000) {
    ks = m.keys()
    s += length(ks)
  }
  return s
}
run()
"#),
        case("lang_maps", "values", r#"
function run() {
  m = {}
  for i in range(64) {
    m[i] = i
  }
  s = 0
  for i in range(1000) {
    vs = m.values()
    s += length(vs)
  }
  return s
}
run()
"#),
        case("lang_maps", "items", r#"
function run() {
  m = {}
  for i in range(64) {
    m[i] = i
  }
  s = 0
  for i in range(300) {
    its = m.items()
    s += length(its)
  }
  return s
}
run()
"#),
        case("lang_maps", "pop", r#"
function run() {
  m = {}
  for i in range(1000) {
    m[i] = i
  }
  s = 0
  for i in range(1000) {
    s += m.pop(i)
  }
  return s
}
run()
"#),
        case("lang_maps", "pop_default", r#"
function run() {
  s = 0
  for r in range(200) {
    m = {0: 1, 1: 2, 2: 3, 3: 4}
    for i in range(8) {
      s += m.pop(i, 0)
    }
  }
  return s
}
run()
"#),
        case("lang_maps", "remove_method", r#"
function run() {
  s = 0
  for r in range(500) {
    m = {0: 1, 1: 2, 2: 3, 3: 4}
    s += m.remove(1)
  }
  return s
}
run()
"#),
        case("lang_maps", "clear_recreate", r#"
function run() {
  s = 0
  for i in range(1000) {
    m = {"a": 1, "b": 2, "c": 3, "d": 4}
    m.clear()
    s += length(m)
  }
  return s
}
run()
"#),
        case("lang_maps", "cow_set", r#"
function run() {
  base = {}
  for i in range(64) {
    base[i] = i
  }
  s = 0
  for i in range(500) {
    m = base
    m[999] = i
    s += length(m)
  }
  return s
}
run()
"#),
        case("lang_maps", "entry_update", r#"
function run() {
  keys = ["a", "b", "c", "d", "e", "f", "g", "h"]
  counts = {}
  for key in keys {
    counts[key] = 0
  }
  for i in range(5000) {
    key = keys[i % 8]
    counts[key] = counts.get(key, 0) + 1
  }
  return counts["a"]
}
run()
"#),
        case("lang_maps", "dot_get", r#"
function run() {
  m = {"x": 1, "y": 2, "z": 3}
  s = 0
  for i in range(20000) {
    s += m.x
  }
  return s
}
run()
"#),
        case("lang_maps", "dot_set", r#"
function run() {
  m = {"x": 0, "y": 0}
  for i in range(5000) {
    m.x = i
  }
  return m.x
}
run()
"#),
        case("lang_maps", "equality", r#"
function run() {
  a = {}
  b = {}
  for i in range(32) {
    a[i] = i * 2
    b[i] = i * 2
  }
  s = 0
  for i in range(200) {
    if a == b { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_maps", "bytes_key", r#"
function run() {
  m = {b"a": 1, b"b": 2, b"c": 3, b"d": 4}
  s = 0
  for i in range(10000) {
    s += m[b"c"]
  }
  return s
}
run()
"#),

        // ---- strings -----------------------------------------------------
        case("lang_strings", "concat", r#"
function run() {
  s = ""
  for i in range(10000) {
    s = "ab" + "cd"
  }
  return s
}
run()
"#),
        case("lang_strings", "concat_grow", r#"
function run() {
  s = ""
  for i in range(200) {
    s = s + "x"
  }
  return length(s)
}
run()
"#),
        case("lang_strings", "repeat", r#"
function run() {
  s = ""
  for i in range(5000) {
    s = "abc" * 20
  }
  return length(s)
}
run()
"#),
        case("lang_strings", "index_ascii", r#"
function run() {
  s = "abcdefghijklmnopqrstuvwxyz"
  c = ""
  for i in range(20000) {
    c = s[i % 26]
  }
  return c
}
run()
"#),
        case("lang_strings", "index_unicode", r#"
function run() {
  s = "aé中😀z"
  c = ""
  for i in range(5000) {
    c = s[i % 5]
  }
  return c
}
run()
"#),
        case("lang_strings", "length_ascii", r#"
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
        case("lang_strings", "length_unicode", r#"
function run() {
  s = "aé中😀z"
  n = 0
  for i in range(20000) {
    n += length(s)
  }
  return n
}
run()
"#),
        case("lang_strings", "slice", r#"
function run() {
  s = "abcdefghijklmnopqrstuvwxyz"
  t = ""
  for i in range(5000) {
    t = s[2:20]
  }
  return t
}
run()
"#),
        case("lang_strings", "slice_step", r#"
function run() {
  s = "abcdefghijklmnopqrstuvwxyz"
  t = ""
  for i in range(3000) {
    t = s[::2]
  }
  return t
}
run()
"#),
        case("lang_strings", "slice_reverse", r#"
function run() {
  s = "abcdefghijklmnopqrstuvwxyz"
  t = ""
  for i in range(3000) {
    t = s[::-1]
  }
  return t
}
run()
"#),
        case("lang_strings", "upper", r#"
function run() {
  s = "the quick brown fox jumps over the lazy dog"
  t = ""
  for i in range(3000) {
    t = s.upper()
  }
  return t
}
run()
"#),
        case("lang_strings", "lower", r#"
function run() {
  s = "THE QUICK BROWN FOX JUMPS OVER THE LAZY DOG"
  t = ""
  for i in range(3000) {
    t = s.lower()
  }
  return t
}
run()
"#),
        case("lang_strings", "strip", r#"
function run() {
  s = "   hello world   "
  t = ""
  for i in range(5000) {
    t = s.strip()
  }
  return t
}
run()
"#),
        case("lang_strings", "lstrip_rstrip", r#"
function run() {
  s = "   hello world   "
  t = ""
  for i in range(3000) {
    t = s.lstrip()
    t = s.rstrip()
  }
  return t
}
run()
"#),
        case("lang_strings", "trim_alias", r#"
function run() {
  s = "   hello world   "
  t = ""
  for i in range(5000) {
    t = s.trim()
  }
  return t
}
run()
"#),
        case("lang_strings", "split_whitespace", r#"
function run() {
  s = "the quick brown fox jumps over the lazy dog"
  n = 0
  for i in range(2000) {
    parts = s.split()
    n += length(parts)
  }
  return n
}
run()
"#),
        case("lang_strings", "split_sep", r#"
function run() {
  s = "a,b,c,d,e,f,g,h,i,j"
  n = 0
  for i in range(2000) {
    parts = s.split(",")
    n += length(parts)
  }
  return n
}
run()
"#),
        case("lang_strings", "join", r#"
function run() {
  xs = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p"]
  t = ""
  for i in range(2000) {
    t = ",".join(xs)
  }
  return t
}
run()
"#),
        case("lang_strings", "replace", r#"
function run() {
  s = "The quick brown fox jumps over the lazy dog. The quick brown fox."
  t = ""
  for i in range(2000) {
    t = s.replace("quick", "slow")
  }
  return t
}
run()
"#),
        case("lang_strings", "contains", r#"
function run() {
  s = "the quick brown fox jumps over the lazy dog"
  n = 0
  for i in range(10000) {
    if s.contains("brown") { n += 1 }
  }
  return n
}
run()
"#),
        case("lang_strings", "starts_with", r#"
function run() {
  s = "the quick brown fox jumps over the lazy dog"
  n = 0
  for i in range(10000) {
    if s.starts_with("the") { n += 1 }
  }
  return n
}
run()
"#),
        case("lang_strings", "ends_with", r#"
function run() {
  s = "the quick brown fox jumps over the lazy dog"
  n = 0
  for i in range(10000) {
    if s.ends_with("dog") { n += 1 }
  }
  return n
}
run()
"#),
        case("lang_strings", "find_hit", r#"
function run() {
  s = "the quick brown fox jumps over the lazy dog"
  n = 0
  for i in range(10000) {
    n += s.find("brown")
  }
  return n
}
run()
"#),
        case("lang_strings", "find_miss", r#"
function run() {
  s = "the quick brown fox jumps over the lazy dog"
  n = 0
  for i in range(10000) {
    n += s.find("zebra")
  }
  return n
}
run()
"#),
        case("lang_strings", "equality", r#"
function run() {
  a = "the quick brown fox"
  n = 0
  for i in range(10000) {
    if a == "the quick brown fox" { n += 1 }
  }
  return n
}
run()
"#),
        case("lang_strings", "less_than", r#"
function run() {
  a = "the quick brown fox"
  n = 0
  for i in range(10000) {
    if a < "the quick brown foy" { n += 1 }
  }
  return n
}
run()
"#),
        case("lang_strings", "in_membership", r#"
function run() {
  s = "the quick brown fox jumps over the lazy dog"
  n = 0
  for i in range(10000) {
    if "brown" in s { n += 1 }
  }
  return n
}
run()
"#),
        case("lang_strings", "fstring_simple", r#"
function run() {
  s = ""
  for i in range(10000) {
    s = f"value={i}"
  }
  return s
}
run()
"#),
        case("lang_strings", "fstring_multi", r#"
function run() {
  name = "fox"
  s = ""
  for i in range(5000) {
    s = f"{i}:{i + 1}:{name}:{i * 2}"
  }
  return s
}
run()
"#),
        case("lang_strings", "fstring_literal_braces", r#"
function run() {
  s = ""
  for i in range(5000) {
    s = f"{{x}}={i}"
  }
  return s
}
run()
"#),
        case("lang_strings", "copy", r#"
function run() {
  s = "abcdefghijklmnopqrstuvwxyz"
  t = ""
  for i in range(10000) {
    t = s.copy()
  }
  return t
}
run()
"#),

        // ---- bytes -------------------------------------------------------
        case("lang_bytes", "index", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(20000) {
    s += b[i % 26]
  }
  return s
}
run()
"#),
        case("lang_bytes", "negative_index", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(20000) {
    s += b[-1]
  }
  return s
}
run()
"#),
        case("lang_bytes", "length_method", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(20000) {
    s += b.length()
  }
  return s
}
run()
"#),
        case("lang_bytes", "get_method", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(10000) {
    s += b.get(i % 26)
  }
  return s
}
run()
"#),
        case("lang_bytes", "slice", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(3000) {
    c = b[2:20]
    s += length(c)
  }
  return s
}
run()
"#),
        case("lang_bytes", "slice_step", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(3000) {
    c = b[::2]
    s += length(c)
  }
  return s
}
run()
"#),
        case("lang_bytes", "slice_reverse", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(3000) {
    c = b[::-1]
    s += length(c)
  }
  return s
}
run()
"#),
        case("lang_bytes", "concat", r#"
function run() {
  b = b""
  for i in range(5000) {
    b = b"ab" + b"cd"
  }
  return length(b)
}
run()
"#),
        case("lang_bytes", "repeat", r#"
function run() {
  b = b""
  for i in range(3000) {
    b = b"abc" * 20
  }
  return length(b)
}
run()
"#),
        case("lang_bytes", "contains_byte", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(10000) {
    if b.contains(122) { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_bytes", "contains_seq", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(10000) {
    if b.contains(b"xyz") { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_bytes", "find_byte", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(10000) {
    s += b.find(122)
  }
  return s
}
run()
"#),
        case("lang_bytes", "find_seq", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(10000) {
    s += b.find(b"xyz")
  }
  return s
}
run()
"#),
        case("lang_bytes", "hex", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz012345"
  s = ""
  for i in range(2000) {
    s = b.hex()
  }
  return length(s)
}
run()
"#),
        case("lang_bytes", "decode", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz012345"
  s = ""
  for i in range(3000) {
    s = b.decode()
  }
  return length(s)
}
run()
"#),
        case("lang_bytes", "to_list", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz012345"
  xs = []
  for i in range(2000) {
    xs = b.to_list()
  }
  return length(xs)
}
run()
"#),
        case("lang_bytes", "append", r#"
function run() {
  b = b""
  for i in range(2000) {
    b.append(i % 256)
  }
  return length(b)
}
run()
"#),
        case("lang_bytes", "push_alias", r#"
function run() {
  b = b""
  for i in range(2000) {
    b.push(i % 256)
  }
  return length(b)
}
run()
"#),
        case("lang_bytes", "extend", r#"
function run() {
  chunk = b"abcdefgh"
  b = b""
  for i in range(500) {
    b.extend(chunk)
  }
  return length(b)
}
run()
"#),
        case("lang_bytes", "pop_end", r#"
function run() {
  b = b"abcd" * 200
  s = 0
  for i in range(800) {
    s += b.pop()
  }
  return s
}
run()
"#),
        case("lang_bytes", "pop_index", r#"
function run() {
  b = b"abcd" * 50
  s = 0
  for i in range(200) {
    s += b.pop(0)
  }
  return s
}
run()
"#),
        case("lang_bytes", "reverse", r#"
function run() {
  base = b"abcdefghijklmnopqrstuvwxyz012345"
  s = 0
  for i in range(1000) {
    b = base.copy()
    b.reverse()
    s += b[0]
  }
  return s
}
run()
"#),
        case("lang_bytes", "clear_recreate", r#"
function run() {
  s = 0
  for i in range(1000) {
    b = b"abcdefgh"
    b.clear()
    s += length(b)
  }
  return s
}
run()
"#),
        case("lang_bytes", "index_assign", r#"
function run() {
  b = b"abcdefgh"
  for i in range(5000) {
    b[i % 8] = i % 256
  }
  return b[0]
}
run()
"#),
        case("lang_bytes", "cow_append", r#"
function run() {
  base = b"abcdefgh"
  s = 0
  for i in range(1000) {
    b = base
    b.append(i % 256)
    s += length(b)
  }
  return s
}
run()
"#),
        case("lang_bytes", "equality", r#"
function run() {
  a = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(10000) {
    if a == b"abcdefghijklmnopqrstuvwxyz" { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_bytes", "less_than", r#"
function run() {
  a = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(10000) {
    if a < b"abcdefghijklmnopqrstuvwxyy" { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_bytes", "in_membership", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  s = 0
  for i in range(10000) {
    if b"xyz" in b { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_bytes", "copy", r#"
function run() {
  b = b"abcdefghijklmnopqrstuvwxyz"
  c = b""
  for i in range(10000) {
    c = b.copy()
  }
  return length(c)
}
run()
"#),

        // ---- records -----------------------------------------------------
        case("lang_records", "construct", r#"
record Point { x, y }
function run() {
  s = 0
  for i in range(5000) {
    p = Point { x: i, y: i + 1 }
    s += 1
  }
  return s
}
run()
"#),
        case("lang_records", "read", r#"
record Point { x, y }
function run() {
  p = Point { x: 3, y: 4 }
  s = 0
  for i in range(20000) {
    s += p.x
  }
  return s
}
run()
"#),
        case("lang_records", "write", r#"
record Point { x, y }
function run() {
  p = Point { x: 0, y: 0 }
  for i in range(10000) {
    p.x = i
  }
  return p.x
}
run()
"#),
        case("lang_records", "write_shared_cow", r#"
record Point { x, y }
function run() {
  base = Point { x: 1, y: 2 }
  s = 0
  for i in range(1000) {
    p = base
    p.x = i
    s += p.x
  }
  return s
}
run()
"#),
        case("lang_records", "nested_read", r#"
record Point { x, y }
record Line { a, b }
function run() {
  l = Line { a: Point { x: 1, y: 2 }, b: Point { x: 3, y: 4 } }
  s = 0
  for i in range(20000) {
    s += l.a.x + l.b.y
  }
  return s
}
run()
"#),
        case("lang_records", "nested_write", r#"
record Point { x, y }
record Line { a, b }
function run() {
  l = Line { a: Point { x: 0, y: 0 }, b: Point { x: 0, y: 0 } }
  for i in range(5000) {
    l.a.x = i
  }
  return l.a.x
}
run()
"#),
        case("lang_records", "copy", r#"
record Point { x, y }
function run() {
  p = Point { x: 3, y: 4 }
  q = p
  for i in range(10000) {
    q = p.copy()
  }
  return q.x
}
run()
"#),
        case("lang_records", "equality", r#"
record Point { x, y }
function run() {
  p = Point { x: 3, y: 4 }
  q = Point { x: 3, y: 4 }
  s = 0
  for i in range(20000) {
    if p == q { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_records", "type_identity", r#"
record Point { x, y }
function run() {
  s = 0
  for i in range(10000) {
    if Point == Point.copy() { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_records", "map_key", r#"
record Point { x, y }
function run() {
  p = Point { x: 1, y: 2 }
  m = {p: 7}
  s = 0
  for i in range(5000) {
    s += m[p]
  }
  return s
}
run()
"#),

        // ---- enums / match -----------------------------------------------
        case("lang_enums", "nullary_construct", r#"
enum Color { Red, Green, Blue }
function run() {
  s = 0
  for i in range(10000) {
    c = Color.Red
    s += 1
  }
  return s
}
run()
"#),
        case("lang_enums", "payload_construct", r#"
enum Expr { Num { value }, Add { left, right }, Neg { operand } }
function run() {
  s = 0
  for i in range(5000) {
    e = Expr.Num { value: i }
    s += 1
  }
  return s
}
run()
"#),
        case("lang_enums", "equality", r#"
enum Expr { Num { value }, Add { left, right } }
function run() {
  a = Expr.Num { value: 1 }
  b = Expr.Num { value: 1 }
  s = 0
  for i in range(10000) {
    if a == b { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_enums", "map_key", r#"
enum Color { Red, Green, Blue }
function run() {
  m = {Color.Red: 1, Color.Green: 2}
  s = 0
  for i in range(5000) {
    s += m[Color.Green]
  }
  return s
}
run()
"#),
        case("lang_enums", "copy", r#"
enum Expr { Num { value }, Add { left, right } }
function run() {
  e = Expr.Num { value: 1 }
  s = 0
  for i in range(10000) {
    q = e.copy()
    if q == e { s += 1 }
    if Expr == Expr.copy() { s += 1 }
  }
  return s
}
run()
"#),
        case("lang_match", "negative_number_literal", r#"
function run() {
  s = 0
  for i in range(10000) {
    r = match i - 5000 {
      -1 => 1
      0 => 2
      1 => 3
      _ => 0
    }
    s += r
  }
  return s
}
run()
"#),
        case("lang_match", "literal", r#"
function run() {
  s = 0
  for i in range(10000) {
    r = match i % 4 {
      0 => 10
      1 => 20
      2 => 30
      _ => 40
    }
    s += r
  }
  return s
}
run()
"#),
        case("lang_match", "binding_guard", r#"
function run() {
  s = 0
  for i in range(10000) {
    r = match i % 10 {
      n if n < 5 => n
      _ => 0
    }
    s += r
  }
  return s
}
run()
"#),
        case("lang_match", "enum_variant", r#"
enum Shape { Circle { radius }, Rect { width, height }, Empty }
function area(shape) {
  return match shape {
    Shape.Circle { radius } => radius * radius * 3
    Shape.Rect { width, height } => width * height
    Shape.Empty => 0
  }
}
function run() {
  shapes = [Shape.Circle { radius: 2 }, Shape.Rect { width: 3, height: 4 }, Shape.Empty]
  s = 0
  for r in range(3000) {
    for shape in shapes {
      s += area(shape)
    }
  }
  return s
}
run()
"#),
        case("lang_match", "enum_recursive_eval", r#"
enum Expr { Num { value }, Add { left, right }, Neg { operand } }
function eval_expr(e) {
  return match e {
    Expr.Num { value } => value
    Expr.Add { left, right } => eval_expr(left) + eval_expr(right)
    Expr.Neg { operand } => -eval_expr(operand)
  }
}
function build(n) {
  return Expr.Add {
    left: Expr.Num { value: n },
    right: Expr.Neg { operand: Expr.Num { value: n } }
  }
}
function run() {
  tree = build(5)
  s = 0
  for i in range(5000) {
    s += eval_expr(tree)
  }
  return s
}
run()
"#),
        case("lang_match", "nested_pattern", r#"
enum Expr { Num { value }, Add { left, right } }
function is_zero(expr) {
  return match expr {
    Expr.Add { left: Expr.Num { value: 0 }, right: _ } => 1
    Expr.Num { value: 0 } => 2
    _ => 0
  }
}
function run() {
  e = Expr.Add { left: Expr.Num { value: 0 }, right: Expr.Num { value: 5 } }
  s = 0
  for i in range(10000) {
    s += is_zero(e)
  }
  return s
}
run()
"#),
        case("lang_match", "block_arm", r#"
function run() {
  s = 0
  for i in range(5000) {
    match i % 2 {
      0 => { s += 1 }
      _ => { s += 2 }
    }
  }
  return s
}
run()
"#),
        case("lang_match", "string_and_bytes_literal", r#"
function pick(x) {
  return match x {
    "a" => 1
    b"b" => 2
    none => 3
    true => 4
    false => 5
    _ => 6
  }
}
function run() {
  s = 0
  for i in range(5000) {
    s += pick("a")
    s += pick(b"b")
    s += pick(none)
    s += pick(true)
    s += pick(false)
  }
  return s
}
run()
"#),
    ]
}
