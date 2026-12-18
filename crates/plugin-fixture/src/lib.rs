//! Test fixture plugin used by the dynamic native plugin integration tests
//! (SPEC 10.8). Built as a cdylib producing lvtestplugin.dll / liblvtestplugin.so
//! / liblvtestplugin.dylib.

use levitas_plugin::{arity, export_module, Context, Error, NativeResult, Value};

fn add(_ctx: &mut Context, args: &[Value]) -> NativeResult {
    let a = args[0].as_int()?;
    let b = args[1].as_int()?;
    Ok(Value::int(a + b))
}

fn greet(_ctx: &mut Context, args: &[Value]) -> NativeResult {
    let name = if args.is_empty() {
        "world".to_string()
    } else {
        args[0].as_str()?.to_string()
    };
    Ok(Value::str(&format!("hello, {}", name)))
}

fn echo(_ctx: &mut Context, args: &[Value]) -> NativeResult {
    Ok(args[0].clone())
}

fn sum_list(_ctx: &mut Context, args: &[Value]) -> NativeResult {
    let items = args[0].as_list()?;
    let mut total: i64 = 0;
    for item in items {
        total += item.as_int()?;
    }
    Ok(Value::int(total))
}

fn make_pair(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.map(vec![(Value::str("key"), args[0].clone())])
}

fn call_with_script(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &args[1..])
}

fn fail(_ctx: &mut Context, _args: &[Value]) -> NativeResult {
    Err(Error::new("value", "plugin failure"))
}

fn panic_export(_ctx: &mut Context, _args: &[Value]) -> NativeResult {
    panic!("fixture plugin panic");
}

fn version(_ctx: &mut Context) -> NativeResult {
    Ok(Value::str("1.2.3"))
}

export_module! {
    name = "lvtestplugin",
    functions = {
        "add" => arity::exact(2) => add,
        "greet" => arity::range(0, Some(1)) => greet,
        "echo" => arity::exact(1) => echo,
        "sum_list" => arity::exact(1) => sum_list,
        "make_pair" => arity::exact(1) => make_pair,
        "call_with_script" => arity::range(1, None) => call_with_script,
        "fail" => arity::any() => fail,
        "panic_export" => arity::any() => panic_export,
    },
    constants = {
        "VERSION" => version,
    },
}
