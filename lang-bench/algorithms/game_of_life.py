import sys
import time

def run_once():
    size = 42
    grid = []
    for r in range(size):
        row = []
        for c in range(size):
            row.append(False)
        grid.append(row)
    for r in range(1, size - 1):
        for c in range(1, size - 1):
            grid[r][c] = (r * 17 + c * 31) % 7 == 0
    generations = 40
    total_live = 0
    live = 0
    for gen in range(generations):
        next_grid = []
        for r in range(size):
            row = []
            for c in range(size):
                row.append(False)
            next_grid.append(row)
        live = 0
        for r in range(1, size - 1):
            for c in range(1, size - 1):
                neighbors = 0
                if grid[r - 1][c - 1]:
                    neighbors += 1
                if grid[r - 1][c]:
                    neighbors += 1
                if grid[r - 1][c + 1]:
                    neighbors += 1
                if grid[r][c - 1]:
                    neighbors += 1
                if grid[r][c + 1]:
                    neighbors += 1
                if grid[r + 1][c - 1]:
                    neighbors += 1
                if grid[r + 1][c]:
                    neighbors += 1
                if grid[r + 1][c + 1]:
                    neighbors += 1
                alive = grid[r][c]
                if alive and (neighbors == 2 or neighbors == 3):
                    next_grid[r][c] = True
                    live += 1
                elif not alive and neighbors == 3:
                    next_grid[r][c] = True
                    live += 1
        total_live += live
        grid = next_grid
    return f"{total_live} {live} {size}"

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
