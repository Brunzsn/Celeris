import sys
import time

def run_once():
    groups = 2500
    pieces = []
    seed = 8642
    for i in range(groups):
        seed = (seed * 48271) % 1000003
        a = seed % 97 + 1
        seed = (seed * 48271) % 1000003
        b = seed % 89 + 1
        seed = (seed * 48271) % 1000003
        c = seed % 71 + 1
        pieces.append(f"{a} * {b} + {c} - {a}")
    text = " ".join(pieces)
    tokens = []
    i = 0
    n = len(text)
    digits = "0123456789"
    sum_numbers = 0
    num_count = 0
    op_count = 0
    in_num = False
    num = 0
    while i < n:
        ch = text[i]
        if ch == " ":
            if in_num:
                tokens.append([0, num])
                sum_numbers += num
                num_count += 1
                num = 0
                in_num = False
        elif digits.find(ch) >= 0:
            d = digits.find(ch)
            num = num * 10 + d
            in_num = True
        else:
            if in_num:
                tokens.append([0, num])
                sum_numbers += num
                num_count += 1
                num = 0
                in_num = False
            op = 0
            if ch == "+":
                op = 1
            elif ch == "-":
                op = 2
            elif ch == "*":
                op = 3
            tokens.append([1, op])
            op_count += 1
        i += 1
    if in_num:
        tokens.append([0, num])
        sum_numbers += num
        num_count += 1
    checksum = 0
    for kind, value in tokens:
        if kind == 0:
            checksum = (checksum * 17 + value) % 1000000007
        else:
            checksum = (checksum * 17 + value * 7 + 3) % 1000000007
    return f"{len(text)} {len(tokens)} {num_count} {op_count} {sum_numbers} {checksum}"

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
