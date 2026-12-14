import sys
import time


def run_once():
    base = "The quick brown fox jumps over the lazy dog. "
    text = base * 3000

    counts = {}
    for word in text.lower().split():
        counts[word] = counts.get(word, 0) + 1

    score = 0
    for idx, (word, count) in enumerate(counts.items()):
        score += count * (idx + 1) * len(word)
    return str(len(counts)) + " " + str(score) + " " + str(counts["the"]) + " " + str(counts["quick"])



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