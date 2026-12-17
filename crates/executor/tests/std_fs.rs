#![forbid(unsafe_code)]

//! Bundled `std.fs` (SPEC 10.5): path helpers, text/binary whole-file
//! operations, directory operations, local file handles, streaming
//! line/chunk iterator host values, standard error, and error/arity
//! validation.

use levitas_core::Value;
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "levitas-stdfs-{}-{}-{}",
            std::process::id(),
            name,
            n
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDir { path }
    }
    fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp
}

fn eval(interp: &mut Interpreter, src: &str) -> Value {
    let stmts = parse(src);
    interp
        .run_repl(&stmts)
        .expect("script should run")
        .expect("expected trailing value")
}

fn run_ok(interp: &mut Interpreter, src: &str) {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect("script should run");
}

fn lv_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn string_items(value: &Value) -> Vec<String> {
    match value {
        Value::List(items) => items
            .iter()
            .map(|item| match item {
                Value::Str(s) => (**s).to_owned(),
                other => panic!("expected string, got {}", other.repr()),
            })
            .collect(),
        other => panic!("expected list, got {}", other.repr()),
    }
}

fn run_errors(header: &str, snippets: &[&str]) -> Vec<(String, String)> {
    let mut interp = interp();
    run_ok(&mut interp, header);
    let mut src = String::from("seen = []\n");
    for snippet in snippets {
        src.push_str(&format!(
            "try {{ {snippet} }} catch e {{ seen.append([e.kind, e.message]) }}\n"
        ));
    }
    src.push_str("seen\n");
    let value = eval(&mut interp, &src);
    match value {
        Value::List(items) => items
            .iter()
            .map(|item| match item {
                Value::List(pair) => match (pair.first(), pair.get(1)) {
                    (Some(Value::Str(k)), Some(Value::Str(m))) => ((**k).to_owned(), (**m).to_owned()),
                    _ => panic!("expected [kind, message], got {}", item.repr()),
                },
                _ => panic!("expected pair, got {}", item.repr()),
            })
            .collect(),
        other => panic!("expected list, got {}", other.repr()),
    }
}

fn kinds_and_messages(pairs: &[(String, String)]) -> Vec<(&str, &str)> {
    pairs
        .iter()
        .map(|(k, m)| (k.as_str(), m.as_str()))
        .collect()
}

#[test]
fn path_helpers_and_namespace_are_frozen_and_stable() {
    let mut interp = interp();
    let expected_join = Path::new("a").join("b").join("c");
    let value = eval(
        &mut interp,
        r#"import std.fs
[type(fs), string(fs), type(fs.join), string(fs.join), type(fs.stderr),
 fs.basename("a/b.txt"), fs.basename("dir/"), fs.basename("plain"), fs.basename("/"),
 fs.dirname("a/b.txt"), fs.dirname("plain"), fs.dirname("a/b/"), fs.dirname("/"),
 fs.extension("a.tar.gz"), fs.extension("noext"), fs.extension(".hidden"), fs.extension("a."),
 fs.join("a", "b", "c"), fs.join("solo")]
"#,
    );
    let items = value.as_list().expect("list");
    assert_eq!(items[0].repr(), "\"module\"");
    assert_eq!(items[1].repr(), "\"<module std.fs>\"");
    assert_eq!(items[2].repr(), "\"function\"");
    assert_eq!(items[3].repr(), "\"<native std.fs.join>\"");
    assert_eq!(items[4].repr(), "\"function\"");
    let strs: Vec<String> = items[5..]
        .iter()
        .map(|v| match v {
            Value::Str(s) => (**s).to_owned(),
            other => panic!("expected string, got {}", other.repr()),
        })
        .collect();
    assert_eq!(
        &strs[..12],
        &[
            "b.txt".to_string(),
            "dir".to_string(),
            "plain".to_string(),
            "".to_string(),
            "a".to_string(),
            "".to_string(),
            "a".to_string(),
            "/".to_string(),
            "gz".to_string(),
            "".to_string(),
            "".to_string(),
            "".to_string(),
        ]
    );
    assert_eq!(strs[12], expected_join.to_string_lossy());
    assert_eq!(strs[13], "solo");

    let pairs = run_errors(
        "import std.fs",
        &[
            "fs.join = 1",
            "x = fs.join()",
            "x = fs.basename(1)",
            "x = fs.dirname(none)",
            "x = fs.extension([])",
            "x = fs.join(\"a\", true)",
            "x = fs.nosuch",
        ],
    );
    let seen = kinds_and_messages(&pairs);
    assert_eq!(seen[0].0, "immutable");
    assert!(seen[0].1.contains("module 'std.fs' is read-only"), "{:?}", seen[0]);
    assert_eq!(seen[1], ("arity", "join() expects at least 1 argument(s), got 0"));
    assert_eq!(seen[2], ("type", "basename() argument must be a string, got number"));
    assert_eq!(seen[3], ("type", "dirname() argument must be a string, got none"));
    assert_eq!(seen[4], ("type", "extension() argument must be a string, got list"));
    assert_eq!(seen[5], ("type", "join() argument must be a string, got bool"));
    assert_eq!(seen[6].0, "key");
}

#[cfg(windows)]
#[test]
fn path_helpers_windows_exact_outputs() {
    let mut interp = interp();
    let value = eval(
        &mut interp,
        r#"import std.fs
        [
          fs.join("root", "dir", "file.txt"), fs.join("solo"), fs.join("a", ""),
          fs.join("", "b"), fs.join("", ""), fs.join("a/", "b"), fs.join("a", "b/"),
          fs.join("a", "/b"), fs.join("a", "C:\\b"), fs.join("a", "C:b"),
          fs.join("a", "\\b"), fs.join("a", "..", "b"), fs.join("a", ".", "b"),
          fs.join(".", "a"), fs.join("..", "a"), fs.join("a", "."), fs.join("/", "a"),
          fs.join("C:\\root", "dir"), fs.join("C:\\root", "\\dir"),
          fs.join("C:\\root", "D:\\dir"), fs.join("root", "", "file"),
          fs.join("a\\", "b"),
          fs.basename(""), fs.basename("/"), fs.basename("\\"),
          fs.basename("C:\\"), fs.basename("a/b.txt"), fs.basename("a\\b.txt"),
          fs.basename("dir/"), fs.basename("dir\\"), fs.basename("plain"),
          fs.basename("."), fs.basename(".."), fs.basename("./"), fs.basename("a/."),
          fs.basename("a/.."), fs.basename("./a"), fs.basename("a/./b"),
          fs.basename("/a"), fs.basename("C:\\a"), fs.basename("C:a"),
          fs.basename(".hidden"),
          fs.dirname(""), fs.dirname("/"), fs.dirname("\\"),
          fs.dirname("C:\\"), fs.dirname("a/b.txt"), fs.dirname("a\\b.txt"),
          fs.dirname("plain"), fs.dirname("a/b/"), fs.dirname("dir/"), fs.dirname("."),
          fs.dirname(".."), fs.dirname("./a"), fs.dirname("../a"), fs.dirname("a/./b"),
          fs.dirname("a/../b"), fs.dirname("/a"), fs.dirname("\\a"),
          fs.dirname("C:\\a"), fs.dirname("C:a"),
          fs.extension(""), fs.extension("a.tar.gz"), fs.extension("noext"),
          fs.extension(".hidden"), fs.extension("a."), fs.extension("a/.hidden"),
          fs.extension("a/.hidden.txt"), fs.extension("..hidden"), fs.extension("..."),
          fs.extension("..txt"), fs.extension("a..b"), fs.extension("dir/"),
          fs.extension(".hidden.txt")
        ]
"#,
    );
    let expected: Vec<String> = [
        "root\\dir\\file.txt", "solo", "a\\", "b", "",
        "a/b", "a\\b/", "/b", "C:\\b", "C:b", "\\b",
        "a\\..\\b", "a\\.\\b", ".\\a", "..\\a",
        "a\\.", "/a", "C:\\root\\dir", "C:\\dir",
        "D:\\dir", "root\\file", "a\\b",
        "", "", "", "", "b.txt", "b.txt", "dir", "dir", "plain", ".", "..", ".",
        "a", "..", "a", "b", "a", "a", "a", ".hidden",
        "", "/", "\\", "C:\\", "a", "a", "", "a", "", "", "", ".",
        "..", "a", "a/..", "/", "\\", "C:\\", "C:",
        "", "gz", "", "", "", "", "txt", "hidden", "", "txt", "b", "", "txt",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(string_items(&value), expected);
}

#[test]
fn path_helpers_portable_edge_outputs() {
    let mut interp = interp();
    let value = eval(
        &mut interp,
        r#"import std.fs
        [fs.join("a/", "b"), fs.join("a", "/b"), fs.join("/", "a"), fs.join("solo"),
         fs.join("a", "b/"),
         fs.basename(""), fs.basename("/"), fs.basename("a/b.txt"), fs.basename("dir/"),
         fs.basename("plain"), fs.basename("."), fs.basename(".."), fs.basename("a/."),
         fs.basename("a/.."), fs.basename("./a"),
         fs.dirname(""), fs.dirname("/"), fs.dirname("a/b.txt"), fs.dirname("plain"),
         fs.dirname("a/b/"), fs.dirname("./a"), fs.dirname("/a"),
         fs.extension("a.tar.gz"), fs.extension(".hidden"), fs.extension("a."),
         fs.extension("a/.hidden.txt"), fs.extension("..hidden"), fs.extension("noext")]
"#,
    );
    let expected: Vec<String> = [
        "a/b", "/b", "/a", "solo",
        "", "", "b.txt", "dir", "plain", ".", "..", "a", "..", "a",
        "", "/", "a", "", "a", ".", "/",
        "gz", "", "", "txt", "hidden", "",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    // join("a", "b/") inserts the platform separator; it is pinned
    // literally in the Windows test above and computed here.
    let mut items = string_items(&value);
    let joined_trailing = items[4].clone();
    assert_eq!(joined_trailing, Path::new("a").join("b/").to_string_lossy());
    items.remove(4);
    assert_eq!(items, expected);
}

#[cfg(unix)]
#[test]
fn list_dir_non_utf8_names_are_lossy() {
    use std::os::unix::ffi::OsStringExt;
    let dir = TempDir::new("lossy");
    let bad_name = std::ffi::OsString::from_vec(vec![0xff, b'x', b'.', b't', b'x', b't']);
    let bad = dir.path.join(bad_name);
    std::fs::write(&bad, "x").unwrap();
    let mut interp = interp();
    let src = format!("import std.fs\nfs.list_dir({})\n", lv_path(&dir.path));
    let value = eval(&mut interp, &src);
    assert_eq!(string_items(&value), vec!["\u{fffd}x.txt".to_string()]);
}

#[test]
fn text_and_binary_whole_file_operations_round_trip() {
    let dir = TempDir::new("text");
    let txt = dir.join("note.txt");
    let bin = dir.join("data.bin");
    let mut interp = interp();
    let src = format!(
        r#"import std.fs
p = {}
b = {}
fs.write_text(p, "hello\n")
fs.append_text(p, "world")
text = fs.read_text(p)
ex1 = fs.exists(p)
fs.write_bytes(b, bytes([0, 255, 1]))
fs.append_bytes(b, bytes([2]))
data = fs.read_bytes(b)
ex2 = fs.exists(b)
ex_missing = fs.exists({})
[text, ex1, ex2, ex_missing, data.hex()]
"#,
        lv_path(&txt),
        lv_path(&bin),
        lv_path(&dir.join("missing.txt")),
    );
    let value = eval(&mut interp, &src);
    let items = value.as_list().expect("list");
    assert_eq!(items[0].repr(), "\"hello\\nworld\"");
    assert_eq!(items[1].repr(), "true");
    assert_eq!(items[2].repr(), "true");
    assert_eq!(items[3].repr(), "false");
    assert_eq!(items[4].repr(), "\"00ff0102\"");
    assert_eq!(std::fs::read_to_string(&txt).unwrap(), "hello\nworld");
    assert_eq!(std::fs::read(&bin).unwrap(), vec![0, 255, 1, 2]);

    // A fresh write_text truncates, append_text creates the file if absent.
    let fresh = dir.join("fresh.txt");
    let src2 = format!(
        r#"fs.append_text({}, "a")
fs.append_text({}, "b")
fs.write_text({}, "new")
fs.write_bytes({}, bytes([7]))
fs.read_bytes({}).hex()
"#,
        lv_path(&fresh),
        lv_path(&fresh),
        lv_path(&fresh),
        lv_path(&bin),
        lv_path(&bin),
    );
    let value2 = eval(&mut interp, &src2);
    assert_eq!(value2.repr(), "\"07\"");
    assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "new");

    let missing = dir.join("no_such_file.txt");
    let missing_path = lv_path(&missing);
    let bad = dir.join("bad.txt");
    let bad_path = lv_path(&bad);
    std::fs::write(&bad, [0xff, 0xfe]).unwrap();
    let pairs = run_errors(
        "import std.fs",
        &[
            &format!("x = fs.read_text({})", missing_path),
            &format!("x = fs.read_bytes({})", missing_path),
            &format!("x = fs.read_text({})", bad_path),
            "x = fs.write_text(1, \"a\")",
            "x = fs.write_text(\"p\", 1)",
            "x = fs.append_text(\"p\", none)",
            "x = fs.read_bytes([])",
            "x = fs.write_bytes(\"p\", \"text\")",
            "x = fs.append_bytes(\"p\", [1])",
        ],
    );
    let seen = kinds_and_messages(&pairs);
    assert_eq!(seen[0].0, "io");
    assert!(seen[0].1.starts_with("cannot read"), "{:?}", seen[0]);
    assert_eq!(seen[1].0, "io");
    assert_eq!(seen[2].0, "io");
    assert!(seen[2].1.contains("valid UTF-8"), "{:?}", seen[2]);
    assert_eq!(seen[3], ("type", "write_text() path must be a string, got number"));
    assert_eq!(seen[4], ("type", "write_text() text must be a string, got number"));
    assert_eq!(seen[5], ("type", "append_text() text must be a string, got none"));
    assert_eq!(seen[6], ("type", "read_bytes() argument must be a string, got list"));
    assert_eq!(seen[7], ("type", "write_bytes() data must be bytes, got string"));
    assert_eq!(seen[8], ("type", "append_bytes() data must be bytes, got list"));
}

#[test]
fn directory_listing_mkdir_rename_remove_and_cwd() {
    let dir = TempDir::new("dirs");
    let root = lv_path(&dir.path);
    let file_a = dir.join("nested").join("a.txt");
    let file_b = dir.join("nested").join("b.txt");
    let moved = dir.join("nested").join("c.txt");
    let mut interp = interp();
    let src = format!(
        r#"import std.fs
root = {root}
fs.mkdir(fs.join(root, "nested"))
fs.mkdir_all(fs.join(fs.join(root, "nested"), "deep"))
pa = fs.join(fs.join(root, "nested"), "a.txt")
pb = fs.join(fs.join(root, "nested"), "b.txt")
fs.write_text(pb, "b")
fs.write_text(pa, "a")
entries = fs.list_dir(fs.join(root, "nested"))
alias_entries = fs.read_dir(fs.join(root, "nested"))
cwd_value = fs.cwd()
fs.rename(pa, fs.join(fs.join(root, "nested"), "c.txt"))
entries2 = fs.list_dir(fs.join(root, "nested"))
fs.remove(fs.join(fs.join(root, "nested"), "c.txt"))
entries3 = fs.list_dir(fs.join(root, "nested"))
fs.remove(fs.join(fs.join(root, "nested"), "deep"))
exists_deep = fs.exists(fs.join(fs.join(root, "nested"), "deep"))
[entries, alias_entries, entries2, entries3, exists_deep, cwd_value, fs.exists(fs.join(root, "nested")), type(cwd_value)]
"#,
        root = root
    );
    let value = eval(&mut interp, &src);
    let items = value.as_list().expect("list");
    assert_eq!(string_items(&items[0]), vec!["a.txt", "b.txt", "deep"]);
    assert_eq!(string_items(&items[1]), vec!["a.txt", "b.txt", "deep"]);
    assert_eq!(string_items(&items[2]), vec!["b.txt", "c.txt", "deep"]);
    assert_eq!(string_items(&items[3]), vec!["b.txt", "deep"]);
    assert_eq!(items[4].repr(), "false");
    assert_eq!(items[5].repr(), Value::str_owned(std::env::current_dir().unwrap().to_string_lossy().into_owned()).repr());
    assert_eq!(items[6].repr(), "true");
    assert_eq!(items[7].repr(), "\"string\"");

    let empty_dir = dir.join("empty");
    std::fs::create_dir(&empty_dir).unwrap();
    let nonempty = dir.join("nested");
    let pairs = run_errors(
        "import std.fs",
        &[
            &format!("x = fs.mkdir({})", lv_path(&empty_dir)),
            &format!("x = fs.remove({})", lv_path(&nonempty)),
            &format!("x = fs.remove({})", lv_path(&dir.join("missing"))),
            &format!("x = fs.rename({}, {})", lv_path(&file_a), lv_path(&moved)),
            &format!("x = fs.list_dir({})", lv_path(&file_b)),
            "x = fs.exists(1)",
            "x = fs.rename(1, \"b\")",
            "x = fs.rename(\"a\", none)",
        ],
    );
    let seen = kinds_and_messages(&pairs);
    assert_eq!(seen[0].0, "io");
    assert_eq!(seen[1].0, "io");
    assert_eq!(seen[2].0, "io");
    assert_eq!(seen[3].0, "io");
    assert_eq!(seen[4].0, "io");
    assert!(seen[4].1.starts_with("list_dir() cannot list"), "{:?}", seen[4]);
    assert_eq!(seen[5], ("type", "exists() argument must be a string, got number"));
    assert_eq!(seen[6], ("type", "rename() from path must be a string, got number"));
    assert_eq!(seen[7], ("type", "rename() to path must be a string, got none"));
}

#[test]
fn file_handles_modes_mixed_operations_and_close() {
    let dir = TempDir::new("handles");
    let p = dir.join("f.txt");
    let p_path = lv_path(&p);
    let mut interp = interp();
    let src = format!(
        r#"import std.fs
p = {p_path}
f = fs.open(p, "w")
info = [type(f), string(f), f.path, f == f.copy(), f == fs.open]
f.write_text("alpha\nbeta\n")
f.write_bytes(bytes([0, 1, 2]))
f.flush()
f.close()
again = f.close()
closed = []
try {{ f.read_text() }} catch e {{ closed.append([e.kind, e.message]) }}
g = fs.open(p, "a")
g.write_bytes(bytes([9]))
g.close()
r = fs.open(p)
first = r.read(5).hex()
rest = r.read_bytes().hex()
eof = r.read(10).hex()
r.close()
txt = fs.read_text(p)
txt_hex = bytes(txt).hex()
b = fs.read_bytes(p).hex()
[info, again, closed, first, rest, eof, txt_hex, b]
"#,
        p_path = p_path
    );
    let value = eval(&mut interp, &src);
    let items = value.as_list().expect("list");
    let info = items[0].as_list().expect("info list");
    assert_eq!(info[0].repr(), "\"host\"");
    let display = match &info[1] {
        Value::Str(s) => (**s).to_owned(),
        other => panic!("{}", other.repr()),
    };
    assert!(display.starts_with("<file "), "{display}");
    assert_eq!(info[2].repr(), format!("\"{}\"", p.to_string_lossy().replace('\\', "\\\\")));
    assert_eq!(info[3].repr(), "true");
    assert_eq!(info[4].repr(), "false");
    assert_eq!(items[1].repr(), "none");
    let closed = items[2].as_list().expect("closed");
    assert_eq!(closed.len(), 1);
    let closed_pair = closed[0].as_list().expect("pair");
    assert_eq!(closed_pair[0].repr(), "\"host\"");
    assert!(closed_pair[1].repr().contains("closed"), "{}", closed_pair[1].repr());
    assert_eq!(items[3].repr(), "\"616c706861\"");
    assert_eq!(items[4].repr(), "\"0a626574610a00010209\"");
    assert_eq!(items[5].repr(), "\"\"");
    assert_eq!(items[6].repr(), "\"616c7068610a626574610a00010209\"");
    assert_eq!(std::fs::read(&p).unwrap(), b"alpha\nbeta\n\x00\x01\x02\x09");
    assert_eq!(items[7].repr(), "\"616c7068610a626574610a00010209\"");

    let lines_path = dir.join("lines.txt");
    let lines_src = format!(
        r#"f = fs.open({}, "r")
[f.read_line(), f.read_line(), f.read_line(), f.read_line(), f.read_line()]
"#,
        lv_path(&lines_path)
    );
    std::fs::write(&lines_path, "one\r\ntwo\n\nlast").unwrap();
    let lines = eval(&mut interp, &lines_src);
    let lv_items = lines.as_list().expect("lines");
    assert_eq!(lv_items[0].repr(), "\"one\"");
    assert_eq!(lv_items[1].repr(), "\"two\"");
    assert_eq!(lv_items[2].repr(), "\"\"");
    assert_eq!(lv_items[3].repr(), "\"last\"");
    assert_eq!(lv_items[4].repr(), "none");

    let bad = dir.join("bad.bin");
    std::fs::write(&bad, [0xff]).unwrap();
    let ro = dir.join("ro.txt");
    std::fs::write(&ro, "abc").unwrap();
    let pairs = run_errors(
        "import std.fs",
        &[
            &format!("f = fs.open({}, \"x\")", p_path),
            &format!("f = fs.open({}, 1)", p_path),
            "f = fs.open(1)",
            &format!("f = fs.open({})", lv_path(&dir.join("missing.txt"))),
            &format!("f = fs.open({}, \"r\")\nf.write_text(\"x\")", p_path),
            &format!("f = fs.open({}, \"w\")\nf.read_bytes()", p_path),
            &format!("f = fs.open({}, \"r\")\nf.read_text()", lv_path(&bad)),
            &format!("f = fs.open({}, \"r\")\nf.read(true)", p_path),
            &format!("f = fs.open({}, \"r\")\nf.read(0 - 1)", p_path),
            &format!("f = fs.open({}, \"r\")\nf.read(1.5)", p_path),
            &format!("f = fs.open({}, \"r\")\nf.write_bytes(\"x\")", p_path),
            &format!("f = fs.open({}, \"r\")\nf.close()\ng = f.copy()\ng.read(1)", p_path),
            &format!("f = fs.open({}, \"r\")\nf.close()\nf.close()", p_path),
        ],
    );
    let seen = kinds_and_messages(&pairs);
    assert_eq!(seen[0].0, "value");
    assert_eq!(seen[0].1, "open() invalid mode 'x'");
    assert_eq!(seen[1], ("type", "open() mode must be a string, got number"));
    assert_eq!(seen[2], ("type", "open() argument must be a string, got number"));
    assert_eq!(seen[3].0, "io");
    assert_eq!(seen[4].0, "io");
    assert!(seen[4].1.contains("not open for writing"), "{:?}", seen[4]);
    assert_eq!(seen[5].0, "io");
    assert!(seen[5].1.contains("not open for reading"), "{:?}", seen[5]);
    assert_eq!(seen[6].0, "io");
    assert_eq!(seen[7], ("type", "read() count must be a number, got bool"));
    assert_eq!(seen[8].0, "value");
    assert!(seen[8].1.contains("must not be negative"), "{:?}", seen[8]);
    assert_eq!(seen[9].0, "type");
    assert!(seen[9].1.contains("must be an integer"), "{:?}", seen[9]);
    assert_eq!(seen[10].0, "type");
    assert!(seen[10].1.contains("must be bytes"), "{:?}", seen[10]);
    assert_eq!(seen[11].0, "host");
    assert!(seen[11].1.contains("closed"), "{:?}", seen[11]);
    // The final snippet (repeated close) succeeds and contributes no error.
    assert_eq!(seen.len(), 12);
}

#[test]
fn lines_and_chunks_streaming_iterators() {
    let dir = TempDir::new("stream");
    let text = dir.join("lines.txt");
    std::fs::write(&text, "one\r\ntwo\n\nthree").unwrap();
    let bin = dir.join("data.bin");
    std::fs::write(&bin, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]).unwrap();
    let exact = dir.join("exact.bin");
    std::fs::write(&exact, [1, 2, 3, 4]).unwrap();
    let empty = dir.join("empty.txt");
    std::fs::write(&empty, "").unwrap();
    let bad = dir.join("bad.bin");
    std::fs::write(&bad, [0xff, 0xfe]).unwrap();
    let mut interp = interp();
    let src = format!(
        r#"import std.fs
got = []
for line in fs.lines({text}) {{ got.append(line) }}
chunks = []
for c in fs.chunks({bin}, 4) {{ chunks.append(c.hex()) }}
exact_chunks = []
for c in fs.chunks({exact}, 2) {{ exact_chunks.append(c.hex()) }}
none_chunks = []
for c in fs.chunks({empty}, 3) {{ none_chunks.append(c.hex()) }}
empty_lines = []
for line in fs.lines({empty}) {{ empty_lines.append(line) }}
it = fs.lines({text})
[got, chunks, exact_chunks, none_chunks, empty_lines, type(it), it.next(), it.next(), it.next(), it.next(), it.next()]
"#,
        text = lv_path(&text),
        bin = lv_path(&bin),
        exact = lv_path(&exact),
        empty = lv_path(&empty)
    );
    let value = eval(&mut interp, &src);
    let items = value.as_list().expect("list");
    assert_eq!(string_items(&items[0]), vec!["one", "two", "", "three"]);
    assert_eq!(string_items(&items[1]), vec!["00010203", "04050607", "0809"]);
    assert_eq!(string_items(&items[2]), vec!["0102", "0304"]);
    assert!(items[3].as_list().unwrap().is_empty());
    assert!(items[4].as_list().unwrap().is_empty());
    assert_eq!(items[5].repr(), "\"host\"");
    assert_eq!(items[6].repr(), "[true, \"one\"]");
    assert_eq!(items[7].repr(), "[true, \"two\"]");
    assert_eq!(items[8].repr(), "[true, \"\"]");
    assert_eq!(items[9].repr(), "[true, \"three\"]");
    assert_eq!(items[10].repr(), "[false, none]");

    // Iterator exhaustion is sticky; close is idempotent and later next()
    // is an error, not done.
    let it_src = format!(
        r#"it = fs.lines({text})
it.next()
it.close()
r = it.close()
seen = []
try {{ it.next() }} catch e {{ seen.append([e.kind, e.message]) }}
[r, seen, string(it)]
"#,
        text = lv_path(&text)
    );
    let it_val = eval(&mut interp, &it_src);
    let it_items = it_val.as_list().unwrap();
    assert_eq!(it_items[0].repr(), "none");
    let seen = it_items[1].as_list().unwrap();
    assert_eq!(seen[0].as_list().unwrap()[0].repr(), "\"host\"");
    assert_eq!(it_items[2].repr(), "\"<host lines>\"");

    // A file handle's streaming methods consume from its current position
    // and share that position with the iterator.
    let shared_src = format!(
        r#"f = fs.open({text}, "r")
first = f.read_line()
rest = []
for line in f.lines() {{ rest.append(line) }}
after = f.read_line()
f2 = fs.open({bin}, "r")
head = f2.read(3).hex()
tail = []
for c in f2.chunks(3) {{ tail.append(c.hex()) }}
[first, rest, after, head, tail]
"#,
        text = lv_path(&text),
        bin = lv_path(&bin)
    );
    let shared = eval(&mut interp, &shared_src);
    let s_items = shared.as_list().unwrap();
    assert_eq!(s_items[0].repr(), "\"one\"");
    assert_eq!(string_items(&s_items[1]), vec!["two", "", "three"]);
    assert_eq!(s_items[2].repr(), "none");
    assert_eq!(s_items[3].repr(), "\"000102\"");
    assert_eq!(string_items(&s_items[4]), vec!["030405", "060708", "09"]);

    let pairs = run_errors(
        "import std.fs",
        &[
            &format!("for line in fs.lines({}) {{ }}", lv_path(&bad)),
            &format!("x = fs.chunks({}, 0)", lv_path(&bin)),
            &format!("x = fs.chunks({}, 0 - 2)", lv_path(&bin)),
            &format!("x = fs.chunks({}, 1.5)", lv_path(&bin)),
            &format!("x = fs.chunks({}, \"4\")", lv_path(&bin)),
            &format!("x = fs.lines({})", lv_path(&dir.join("missing.txt"))),
            &format!("f = fs.open({}, \"r\")\nf.chunks(0)", lv_path(&bin)),
            &format!("f = fs.open({}, \"r\")\nf.lines(1)", lv_path(&bin)),
        ],
    );
    let seen = kinds_and_messages(&pairs);
    assert_eq!(seen[0].0, "io");
    assert_eq!(seen[1], ("value", "chunks() size must be positive"));
    assert_eq!(seen[2], ("value", "chunks() size must be positive"));
    assert_eq!(seen[3], ("type", "chunks() size must be an integer"));
    assert_eq!(seen[4], ("type", "chunks() size must be a number, got string"));
    assert_eq!(seen[5].0, "io");
    assert_eq!(seen[6].0, "value");
    assert_eq!(seen[7].0, "arity");
}

struct CaptureStdio {
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl levitas_core::host::ScriptStdio for CaptureStdio {
    fn read_line(&mut self, _buf: &mut String) -> Result<usize, std::io::Error> {
        Ok(0)
    }
    fn write(&mut self, text: &str) -> Result<(), std::io::Error> {
        self.stdout.lock().unwrap().extend_from_slice(text.as_bytes());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), std::io::Error> {
        Ok(())
    }
    fn write_stderr(&mut self, text: &str) -> Result<(), std::io::Error> {
        self.stderr.lock().unwrap().extend_from_slice(text.as_bytes());
        Ok(())
    }
    fn flush_stderr(&mut self) -> Result<(), std::io::Error> {
        Ok(())
    }
}

#[test]
fn stderr_writes_to_standard_error_with_print_formatting() {
    let out = Arc::new(Mutex::new(Vec::new()));
    let err = Arc::new(Mutex::new(Vec::new()));
    let mut interp = interp();
    interp.set_stdio(Box::new(CaptureStdio {
        stdout: out.clone(),
        stderr: err.clone(),
    }));
    let value = eval(
        &mut interp,
        r#"import std.fs
print("out")
fs.stderr("problem", 42)
fs.stderr()
fs.stderr("")
"ok"
"#,
    );
    assert_eq!(value.repr(), "\"ok\"");
    assert_eq!(String::from_utf8(out.lock().unwrap().clone()).unwrap(), "out\n");
    assert_eq!(
        String::from_utf8(err.lock().unwrap().clone()).unwrap(),
        "problem 42\n\n\n"
    );
}

#[test]
fn file_handles_are_local_and_not_transferable() {
    let dir = TempDir::new("transfer");
    let p = dir.join("local.txt");
    std::fs::write(&p, "x").unwrap();
    let mut interp = interp();
    let src = format!(
        r#"import std.fs
from std.channel import channel
f = fs.open({}, "r")
ch = channel(1)
await ch.send(f)
"#,
        lv_path(&p)
    );
    let error = interp
        .run_repl(&parse(&src))
        .expect_err("local host handle must not transfer");
    assert!(error.msg().contains("host") || error.msg().contains("transfer"), "{}", error.msg());
}
