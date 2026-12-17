import sys
import time

def run_once():
    n = 500
    steps = 120
    particles = []
    seed = 4242
    for i in range(n):
        seed = (seed * 48271) % 1000003
        x = seed % 1000
        seed = (seed * 48271) % 1000003
        y = seed % 1000
        seed = (seed * 48271) % 1000003
        vx = seed % 17 + 1
        seed = (seed * 48271) % 1000003
        vy = seed % 13 + 1
        particles.append([x, y, vx, vy])
    checksum = 0
    for step in range(steps):
        for i in range(n):
            p = particles[i]
            x = p[0] + p[2]
            y = p[1] + p[3]
            vx = p[2]
            vy = p[3]
            if x > 1000:
                x -= 1000
                vx = 0 - vx
            if x < 0:
                x += 1000
                vx = 0 - vx
            if y > 1000:
                y -= 1000
                vy = 0 - vy
            if y < 0:
                y += 1000
                vy = 0 - vy
            particles[i] = [x, y, vx, vy]
            checksum = (checksum + x + y * 3) % 1000000007
    return f"{len(particles)} {particles[0][0]} {particles[n - 1][1]} {checksum}"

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
