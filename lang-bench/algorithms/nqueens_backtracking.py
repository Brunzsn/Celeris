import sys
import time

def count_solutions(cols, diag1, diag2, full):
    if cols == full:
        return 1
    total = 0
    avail = full & ~(cols | diag1 | diag2)
    while avail != 0:
        bit = avail & -avail
        avail -= bit
        total += count_solutions(cols | bit, ((diag1 | bit) << 1) & full, (diag2 | bit) >> 1, full)
    return total


def run_once():
    total = 0
    for n in range(8, 12):
        full = (1 << n) - 1
        total += count_solutions(0, 0, 0, full)
    return f"{total}"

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
