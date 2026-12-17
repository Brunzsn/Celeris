import sys
import time

def run_once():
    items = 320
    capacity = 1200
    dp = []
    for w in range(capacity + 1):
        dp.append(0)
    for i in range(items):
        weight = 1 + ((i * 37 + 13) % 97)
        value = 1 + ((i * 91 + 7) % 211)
        w = capacity
        while w >= weight:
            cand = dp[w - weight] + value
            if cand > dp[w]:
                dp[w] = cand
            w -= 1
    checksum = 0
    for idx, v in enumerate(dp):
        checksum = (checksum + v * (idx % 97 + 1)) % 1000000007
    return f"{dp[capacity]} {checksum}"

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
