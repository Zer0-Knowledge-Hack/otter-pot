import * as fs from "fs";
import * as path from "path";
import { LOCAL_CHAIN_ID } from "./otter";

/** Copy of the variables exported by the shell; take it before loading `.env`. */
export type ShellEnv = Readonly<Record<string, string | undefined>>;

function fromDeployments(dir: string, chainId: number, deployKey: string): string | undefined {
  const file = path.join(dir, `${chainId}_latest.json`);
  if (!fs.existsSync(file)) return undefined;
  try {
    const record = JSON.parse(fs.readFileSync(file, "utf8")) as Record<string, { address?: unknown }>;
    const address = record[deployKey]?.address;
    return typeof address === "string" ? address : undefined;
  } catch {
    return undefined; // the deployments file is optional
  }
}

export function resolveAddress(
  flag: string | undefined,
  envName: string,
  chainId: number,
  deployKey: string,
  shellEnv: ShellEnv,
  deploymentsDir: string = path.resolve(__dirname, "../deployments"),
): string | undefined {
  if (flag) return flag;
  const exported = shellEnv[envName];
  if (exported) return exported;
  const deployed = fromDeployments(deploymentsDir, chainId, deployKey);
  if ((chainId === LOCAL_CHAIN_ID || deployKey.startsWith("mock_")) && deployed) return deployed;
  return process.env[envName] || deployed;
}
