import sys
import time

def run_once():
    m = {}
    seed = 777
    checksum = 0
    for step in range(40000):
        seed = (seed * 48271) % 1000003
        key = seed % 1200
        action = seed % 5
        if action < 3:
            old = m.get(key, 0)
            m[key] = (old + seed) % 1000003
            checksum = (checksum + old + 1) % 1000000007
        elif action == 3:
            if key in m:
                v = m[key]
                m.pop(key)
                checksum = (checksum + v) % 1000000007
        else:
            if key in m:
                checksum = (checksum + m[key]) % 1000000007
    sum_keys = 0
    sum_vals = 0
    for k, v in m.items():
        sum_keys = (sum_keys + k) % 1000000007
        sum_vals = (sum_vals + v) % 1000000007
    return f"{len(m)} {sum_keys} {sum_vals} {checksum}"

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
