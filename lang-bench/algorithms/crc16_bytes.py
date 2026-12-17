import sys
import time

def run_once():
    raw = []
    seed = 31337
    for i in range(4096):
        seed = (seed * 48271) % 1000003
        raw.append(seed % 256)
    data = bytes(raw)
    crc = 65535
    repeats = 8
    for rep in range(repeats):
        for i in range(len(data)):
            crc = crc ^ (data[i] << 8)
            for bit in range(8):
                if (crc & 32768) != 0:
                    crc = ((crc << 1) ^ 4129) & 65535
                else:
                    crc = (crc << 1) & 65535
    return f"{len(data)} {repeats} {crc}"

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
