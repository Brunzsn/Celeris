import sys
import time

def run_once():
    capacity = 64
    cache = {}
    order = []
    score = 0
    hits = 0
    misses = 0
    seed = 2024
    for step in range(30000):
        seed = (seed * 48271) % 1000003
        key = seed % 256
        if key in cache:
            val = cache[key] + 1
            cache[key] = val
            idx = 0
            while order[idx] != key:
                idx += 1
            while idx + 1 < len(order):
                order[idx] = order[idx + 1]
                idx += 1
            order[len(order) - 1] = key
            hits += 1
            score = (score + val * 3 + key) % 1000000007
        else:
            if len(order) == capacity:
                old = order[0]
                for j in range(1, capacity):
                    order[j - 1] = order[j]
                order[capacity - 1] = key
                cache.pop(old)
            else:
                order.append(key)
            cache[key] = step + 1
            misses += 1
            score = (score + key + 1) % 1000000007
    return f"{len(cache)} {hits} {misses} {score} {order[0]} {order[len(order) - 1]}"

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
