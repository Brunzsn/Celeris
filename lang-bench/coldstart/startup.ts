import { basename } from "node:path";

interface Config {
  name: string;
  workers: number;
  retries: number;
}

const DEFAULT_CONFIG = '{"name": "levitas", "workers": 4, "retries": 3}';
const CONFIG_PATH = "/etc/levitas/config.json";

function parseConfig(text: string): Config {
  const data = JSON.parse(text) as Record<string, unknown>;
  const rawName = typeof data.name === "string" ? data.name : "app";
  return {
    name: rawName.trim() || "app",
    workers: Math.max(1, Math.trunc(Number(data.workers ?? 1))),
    retries: Math.max(0, Math.trunc(Number(data.retries ?? 0))),
  };
}

function checksum(values: number[]): number {
  let total = 0;
  for (let i = 0; i < values.length; i++) {
    total += values[i] * (i + 1);
  }
  return total;
}

function main(): number {
  const config = parseConfig(DEFAULT_CONFIG);
  const words = config.name.split(/\s+/).filter(Boolean);
  const weights = [4, 9, 16].map((n) => Math.floor(n / 2));
  const score = checksum(weights) + words.length;
  console.log(`${config.name} ${config.workers} ${config.retries} ${score} ${basename(CONFIG_PATH)}`);
  return 0;
}

process.exitCode = main();
