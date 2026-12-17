function runOnce(): string {
  const n = 500;
  const steps = 120;
  const particles: number[][] = [];
  let seed = 4242;
  for (let i = 0; i < n; i++) {
    seed = (seed * 48271) % 1000003;
    const x = seed % 1000;
    seed = (seed * 48271) % 1000003;
    const y = seed % 1000;
    seed = (seed * 48271) % 1000003;
    const vx = seed % 17 + 1;
    seed = (seed * 48271) % 1000003;
    const vy = seed % 13 + 1;
    particles.push([x, y, vx, vy]);
  }
  let checksum = 0;
  for (let step = 0; step < steps; step++) {
    for (let i = 0; i < n; i++) {
      const p = particles[i];
      let x = p[0] + p[2];
      let y = p[1] + p[3];
      let vx = p[2];
      let vy = p[3];
      if (x > 1000) {
        x -= 1000;
        vx = 0 - vx;
      }
      if (x < 0) {
        x += 1000;
        vx = 0 - vx;
      }
      if (y > 1000) {
        y -= 1000;
        vy = 0 - vy;
      }
      if (y < 0) {
        y += 1000;
        vy = 0 - vy;
      }
      particles[i] = [x, y, vx, vy];
      checksum = (checksum + x + y * 3) % 1000000007;
    }
  }
  return String(particles.length) + " " + String(particles[0][0]) + " " + String(particles[n - 1][1]) + " " + String(checksum);
}

function bench(runOnce: () => string): [string, number] {
  runOnce();
  runOnce();
  runOnce();
  const times: number[] = [];
  const started = performance.now();
  let count = 0;
  let result = "";
  while (true) {
    const t0 = performance.now();
    result = runOnce();
    times.push(performance.now() - t0);
    count += 1;
    if (count >= 30 && performance.now() - started >= 300) {
      break;
    }
    if (count >= 1000 || performance.now() - started >= 3000) {
      break;
    }
  }
  times.sort((x, y) => x - y);
  const mid = Math.floor(times.length / 2);
  const median = times.length % 2 === 1 ? times[mid] : (times[mid - 1] + times[mid]) / 2;
  return [result, median];
}

if (process.argv.includes("--warm")) {
  const [result, warmMs] = bench(runOnce);
  console.log(result);
  console.log("warm_ms", warmMs);
} else {
  console.log(runOnce());
}
