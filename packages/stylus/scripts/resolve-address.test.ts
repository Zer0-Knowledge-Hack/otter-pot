/** Run: node --require ts-node/register --test scripts/resolve-address.test.ts */
import { test } from "node:test";
import * as assert from "node:assert/strict";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { LOCAL_CHAIN_ID } from "./otter";
import { resolveAddress } from "./resolve-address";

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "resolve-address-"));
fs.writeFileSync(path.join(dir, `${LOCAL_CHAIN_ID}_latest.json`), JSON.stringify({ treasury_vault: { address: "0xfile" } }));
const resolve = (flag: string | undefined, shell: Record<string, string>) =>
  resolveAddress(flag, "TEST_VAULT_ADDRESS", LOCAL_CHAIN_ID, "treasury_vault", shell, dir);

test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

test("flag wins", () => {
  assert.equal(resolve("0xflag", { TEST_VAULT_ADDRESS: "0xshell" }), "0xflag");
});

test("a variable exported in the shell beats the deployments file on the local chain", () => {
  assert.equal(resolve(undefined, { TEST_VAULT_ADDRESS: "0xshell" }), "0xshell");
});

test("the deployments file beats a value that only comes from .env on the local chain", () => {
  process.env["TEST_VAULT_ADDRESS"] = "0xdotenv";
  try {
    assert.equal(resolve(undefined, {}), "0xfile");
  } finally {
    delete process.env["TEST_VAULT_ADDRESS"];
  }
});
