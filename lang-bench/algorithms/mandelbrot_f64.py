import sys
import time

def run_once():
    width = 100
    height = 75
    max_iter = 100
    count = 0
    checksum = 0
    for py in range(height):
        cy = -1.2 + 2.4 * py / (height - 1)
        for px in range(width):
            cx = -2.0 + 3.0 * px / (width - 1)
            x = 0.0
            y = 0.0
            steps = 0
            escaped = False
            while steps < max_iter:
                x2 = x * x
                y2 = y * y
                if x2 + y2 > 4.0:
                    escaped = True
                    break
                y = 2.0 * x * y + cy
                x = x2 - y2 + cx
                steps += 1
            if escaped:
                count += 1
                checksum += steps * ((px + py * 3) % 17 + 1)
            else:
                checksum += max_iter
    return f"{count} {checksum}"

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
