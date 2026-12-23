/**
 * `scripts/verify-sepolia.mjs` run as a process against a fake JSON-RPC node.
 * Every variable is passed explicitly, so no real `.dev.vars` value can take effect.
 */
import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { fileURLToPath } from "node:url";
import { toFunctionSelector } from "viem";
import { afterEach, describe, expect, it } from "vitest";

const SCRIPT = fileURLToPath(new URL("../scripts/verify-sepolia.mjs", import.meta.url));
const IS_OPERATOR = toFunctionSelector("function isOperator(address)");
const word = (n) => `0x${n.toString(16).padStart(64, "0")}`;
const POOL = `0x${"3".repeat(40)}`;
const USDC = `0x${"4".repeat(40)}`;

/** A healthy deployment; each test breaks exactly one thing. */
const HEALTHY = { poolCode: "0x60", usdcCode: "0x60", isOperator: word(1), decimals: word(6) };

let server;

afterEach(() => server?.close());

async function run(node = {}, env = {}) {
  const chain = { ...HEALTHY, ...node };
  server = createServer((request, response) => {
    let body = "";
    request.on("data", (chunk) => (body += chunk));
    request.on("end", () => {
      const { id, method, params } = JSON.parse(body);
      const reply = {
        eth_chainId: () => "0x66eee",
        eth_blockNumber: () => "0x10",
        eth_getBalance: () => "0x1",
        eth_getCode: () => (params[0].toLowerCase() === POOL ? chain.poolCode : chain.usdcCode),
        eth_call: () => (params[0].data.startsWith(IS_OPERATOR) ? chain.isOperator : chain.decimals),
      }[method]?.();
      response.setHeader("Content-Type", "application/json");
      response.end(JSON.stringify({ jsonrpc: "2.0", id, result: reply ?? null }));
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));

  const child = spawn(process.execPath, [SCRIPT], {
    env: {
      SystemRoot: process.env.SystemRoot,
      CHAIN_ID: "421614",
      CHAIN_RPC_URL: `http://127.0.0.1:${server.address().port}`,
      CHALLENGE_POOL_ADDRESS: POOL,
      USDC_ADDRESS: USDC,
      OPERATOR_PRIVATE_KEY: `0x${"1".repeat(64)}`,
      ...env,
    },
  });
  let output = "";
  child.stdout.on("data", (chunk) => (output += chunk));
  child.stderr.on("data", (chunk) => (output += chunk));
  const code = await new Promise((resolve) => child.on("close", resolve));
  return { code, output };
}

// Each case spawns Node and loads viem, which is slow on a cold start.
describe("verify-sepolia.mjs", { timeout: 30_000 }, () => {
  it("never looks outside the worker package for secrets", () => {
    const source = readFileSync(SCRIPT, "utf8");
    expect(source).not.toMatch(/\b[A-Za-z]:\/(?!\/)|otter-pot\/packages|stylus|PRIVATE_KEY_SEPOLIA/);
  });

  it("exits 0 when every check passes", async () => {
    const { code, output } = await run();
    expect(output).toContain("completed successfully");
    expect(code).toBe(0);
  });

  it.each([
    ["the pool has no bytecode", { poolCode: "0x" }],
    ["the account is not an operator", { isOperator: word(0) }],
    ["isOperator cannot be read", { isOperator: "0x" }],
    ["USDC has no bytecode", { usdcCode: "0x" }],
    ["USDC decimals cannot be read", { decimals: "0x" }],
  ])("exits 1 when %s", async (_name, node) => {
    const { code, output } = await run(node);
    expect(code).toBe(1);
    expect(output).not.toContain("completed successfully");
  });

  it("rejects an RPC URL that only starts with http", async () => {
    const { code, output } = await run({}, { CHAIN_RPC_URL: "httpfoo://invalid" });
    expect(code).toBe(1);
    expect(output).toContain("CHAIN_RPC_URL missing or invalid");
  });
});
