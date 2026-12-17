import sys
import time

def run_once():
    groups = 5000
    program = []
    seed = 9876
    for i in range(groups):
        seed = (seed * 48271) % 1000003
        program.append([0, seed % 101])
        seed = (seed * 48271) % 1000003
        program.append([0, seed % 97])
        program.append([1, 0])
        seed = (seed * 48271) % 1000003
        program.append([0, seed % 89])
        program.append([2, 0])
        seed = (seed * 48271) % 1000003
        program.append([3, seed % 31])
    stack = []
    acc = 0
    executed = 0
    MOD = 1000003
    for op, arg in program:
        executed += 1
        if op == 0:
            stack.append(arg)
        elif op == 1:
            b = stack.pop()
            a = stack.pop()
            stack.append((a + b) % MOD)
        elif op == 2:
            b = stack.pop()
            a = stack.pop()
            stack.append((a * b) % MOD)
        else:
            v = stack.pop()
            stack.append((v * 3 + arg) % MOD)
    while len(stack) > 0:
        acc = (acc * 17 + stack.pop()) % 1000000007
    return f"{executed} {len(program)} {acc}"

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
