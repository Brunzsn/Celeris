import sys
import time

def run_once():
    n = 6000
    values = []
    seed = 12345
    for i in range(n):
        seed = (seed * 48271) % 1000003
        values.append(seed % 100000)
    stack = [[0, n - 1]]
    while len(stack) > 0:
        top = stack.pop()
        lo = top[0]
        hi = top[1]
        if lo >= hi:
            continue
        mid = (lo + hi) >> 1
        pivot = values[mid]
        i = lo
        j = hi
        while i <= j:
            while values[i] < pivot:
                i += 1
            while values[j] > pivot:
                j -= 1
            if i <= j:
                tmp = values[i]
                values[i] = values[j]
                values[j] = tmp
                i += 1
                j -= 1
        if lo < j:
            stack.append([lo, j])
        if i < hi:
            stack.append([i, hi])
    checksum = 0
    for idx, value in enumerate(values):
        checksum = (checksum + value * (idx + 1)) % 1000000007
    return f"{len(values)} {values[0]} {values[n - 1]} {checksum}"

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
