import sys
import time

def run_once():
    alphabet = "abcdef"
    groups = 12000
    seed = 4711
    parts = []
    for i in range(groups):
        seed = (seed * 48271) % 1000003
        ch = alphabet[seed % 6]
        seed = (seed * 48271) % 1000003
        run = 1 + (seed % 9)
        parts.append(ch * run)
    text = "".join(parts)
    i = 0
    runs = 0
    checksum = 0
    encoded_parts = []
    n = len(text)
    while i < n:
        ch = text[i]
        start = i
        i += 1
        while i < n and text[i] == ch:
            i += 1
        count = i - start
        encoded_parts.append(ch)
        encoded_parts.append(str(count))
        runs += 1
        checksum = (checksum * 31 + count * (runs % 13 + 1) + count * count) % 1000000007
    encoded = "".join(encoded_parts)
    return f"{len(text)} {runs} {len(encoded)} {checksum} {encoded[:12]}"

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
