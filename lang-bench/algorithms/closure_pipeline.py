import sys
import time

def make_adder(k):
    return lambda x: x + k


def make_multiplier(k):
    return lambda x: x * k


def map_values(values, f):
    out = []
    for v in values:
        out.append(f(v))
    return out


def filter_values(values, pred):
    out = []
    for v in values:
        if pred(v):
            out.append(v)
    return out


def fold_values(values, f, init):
    acc = init
    for v in values:
        acc = f(acc, v)
    return acc


def run_once():
    n = 12000
    values = []
    seed = 2468
    for i in range(n):
        seed = (seed * 48271) % 1000003
        values.append(seed % 10000)
    add7 = make_adder(7)
    mul3 = make_multiplier(3)
    mapped = map_values(values, lambda x: add7(x))
    filtered = filter_values(mapped, lambda x: x % 5 != 0)
    doubled = map_values(filtered, lambda x: mul3(x))
    total = fold_values(doubled, lambda acc, x: (acc + x) % 1000000007, 0)
    checksum = fold_values(doubled, lambda acc, x: (acc * 31 + x) % 1000000007, 0)
    return f"{len(values)} {len(doubled)} {total} {checksum}"

def bench(run_once):
    run_once()
    run_once()
    run_once()
    times = []
    started = time.perf_counter() * 1000
    count = 0
    result = ""
    while True:
        t0 = time.perf_counter() * 1000
        result = run_once()
        times.append(time.perf_counter() * 1000 - t0)
        count += 1
        if count >= 30 and time.perf_counter() * 1000 - started >= 300:
            break
        if count >= 1000 or time.perf_counter() * 1000 - started >= 3000:
            break
    times.sort()
    mid = len(times) // 2
    median = times[mid] if len(times) % 2 == 1 else (times[mid - 1] + times[mid]) / 2
    return result, median


if "--warm" in sys.argv:
    result, warm_ms = bench(run_once)
    print(result)
    print("warm_ms", warm_ms)
else:
    print(run_once())
