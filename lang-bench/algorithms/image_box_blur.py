import sys
import time

def run_once():
    w = 40
    h = 40
    passes = 12
    grid = []
    for r in range(h + 2):
        row = []
        for c in range(w + 2):
            row.append(0)
        grid.append(row)
    for r in range(1, h + 1):
        for c in range(1, w + 1):
            grid[r][c] = (r * 29 + c * 47 + r * c * 3) % 256
    for pass_idx in range(passes):
        out = []
        for r in range(h + 2):
            row = []
            for c in range(w + 2):
                row.append(0)
            out.append(row)
        for r in range(1, h + 1):
            for c in range(1, w + 1):
                total = grid[r - 1][c - 1] + grid[r - 1][c] + grid[r - 1][c + 1]
                total += grid[r][c - 1] + grid[r][c] + grid[r][c + 1]
                total += grid[r + 1][c - 1] + grid[r + 1][c] + grid[r + 1][c + 1]
                out[r][c] = total >> 4
        grid = out
    checksum = 0
    for r in range(1, h + 1):
        for c in range(1, w + 1):
            checksum = (checksum + grid[r][c] * ((r + c * 3) % 97 + 1)) % 1000000007
    return f"{checksum} {grid[1][1]} {grid[h][w]}"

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
