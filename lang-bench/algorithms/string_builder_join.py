import sys
import time

def run_once():
    alphabet = "abcdefghijklmnopqrstuvwxyz0123456789-,:"
    chunks = []
    for i in range(10000):
        v = (i * 37 + 11) % 1009
        chunks.append(f"row-{i % 500}-{v}")
    joined = ",".join(chunks)
    checksum = 0
    for i in range(len(joined)):
        ch = joined[i]
        v = alphabet.find(ch)
        checksum = (checksum * 33 + v + 1) % 1000000007
    return f"{len(joined)} {len(chunks)} {checksum}"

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
