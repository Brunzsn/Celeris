import sys
import time

def run_once():
    n = 8000
    values = []
    v = 0
    seed = 321
    for i in range(n):
        seed = (seed * 48271) % 1000003
        v += 1 + (seed % 17)
        values.append(v)
    queries = 30000
    hits = 0
    checksum = 0
    for i in range(queries):
        seed = (seed * 48271) % 1000003
        target = seed % (v + 30)
        lo = 0
        hi = n - 1
        found = -1
        while lo <= hi:
            mid = (lo + hi) >> 1
            if values[mid] == target:
                found = mid
                break
            elif values[mid] < target:
                lo = mid + 1
            else:
                hi = mid - 1
        if found >= 0:
            hits += 1
        checksum = (checksum * 31 + found + 1) % 1000000007
    return f"{n} {hits} {checksum}"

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
