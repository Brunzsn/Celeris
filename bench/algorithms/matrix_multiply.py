import sys
import time


def run_once():
    size = 56

    a = []
    b = []
    for i in range(size):
        row_a = []
        row_b = []
        for j in range(size):
            row_a.append(((i * 7 + j * 3) % 11) - 5)
            row_b.append(((i * 5 + j * 11) % 13) - 6)
        a.append(row_a)
        b.append(row_b)

    c = [[0] * size for _ in range(size)]

    for i in range(size):
        for k in range(size):
            aik = a[i][k]
            if aik != 0:
                for j in range(size):
                    c[i][j] += aik * b[k][j]

    checksum = sum(sum(row) for row in c)
    return str(checksum) + " " + str(c[size - 1][size - 1])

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
