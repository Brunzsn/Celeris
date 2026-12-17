import sys
import time

def step(state, event):
    kind = state[0]
    if kind == 0:
        if event == 0:
            return (1, 1)
        return (0, 0)
    if kind == 1:
        count = state[1]
        if event == 1:
            return (2, count * 3)
        if event == 3:
            return (0, 0)
        return (1, count + 1)
    if kind == 2:
        total = state[1]
        if event == 2:
            return (3, total % 11)
        return (2, total + event + 2)
    left = state[1]
    if left == 0:
        return (0, 0)
    return (3, left - 1)


def state_score(state):
    kind = state[0]
    value = state[1]
    if kind == 0:
        return 1
    if kind == 1:
        return value + 2
    if kind == 2:
        return value % 97 + 3
    return value + 4


def run_once():
    state = (0, 0)
    seed = 1357
    checksum = 0
    for step_idx in range(40000):
        seed = (seed * 48271) % 1000003
        event = seed % 4
        state = step(state, event)
        if step_idx % 7 == 0:
            checksum = (checksum * 31 + state_score(state)) % 1000000007
    return f"{state_score(state)} {checksum}"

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
