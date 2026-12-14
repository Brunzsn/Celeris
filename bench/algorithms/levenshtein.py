import sys
import time


def levenshtein(a, b):
    if a == b:
        return 0
    prev = list(range(len(b) + 1))
    for i in range(1, len(a) + 1):
        cur = [i]
        for j in range(1, len(b) + 1):
            cost = 0 if a[i - 1] == b[j - 1] else 1
            deletion = prev[j] + 1
            insertion = cur[j - 1] + 1
            substitution = prev[j - 1] + cost
            cur.append(min(deletion, insertion, substitution))
        prev = cur
    return prev[len(b)]


def run_once():
    alphabet = "abcdefghijklmnopqrstuvwxyz"
    a = ""
    b = ""
    for i in range(28):
        a += alphabet[i % 26]
    for i in range(24):
        b += alphabet[(i * 7 + 3) % 26]

    total = 0
    for _ in range(100):
        total += levenshtein(a, b)
        a = a[1:] + a[0]
        b = b[1:] + b[0]
    return str(total)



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