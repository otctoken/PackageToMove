export type Network = "mainnet" | "testnet" | "devnet";

export type ModuleResult = {
  name: string;
  source: string;
  disassembly: string | null;
  bytecodeSha256?: string;
  functionCount: number;
  structCount: number;
};

export type PackageResult = {
  id: string;
  chainId?: string;
  shortId: string;
  version: string | null;
  digest: string | null;
  modules: ModuleResult[];
  dependencies: string[];
  dependencyVersions?: Record<string, string>;
  dependencyOriginalIds?: Record<string, string>;
  decompilationSkipped?: boolean;
  depth: number;
  status: "ok" | "partial" | "unavailable";
  warning?: string;
};

export type AnalyzeResult = {
  network: Network;
  rootPackage: string;
  packages: PackageResult[];
  stats: {
    packageCount: number;
    moduleCount: number;
    functionCount: number;
    elapsedMs: number;
    truncated: boolean;
  };
  warnings: string[];
};

export type BytecodeVerification = {
  friendFunctions?: string[];
  calledFunctions?: string[];
  canonicalInput: "sui-chain-bytecode";
  auditPolicy: "fail-closed-v1";
  bytecodeSha256: string;
  bytecodeSize: number;
  bytecodeVerified: boolean;
  sourceViewGenerated: boolean;
  functionCount: number;
  instructionCount: number;
  constantCount: number;
  abortCount: number;
  branchCount: number;
  backwardBranchCount: number;
  genericCallCount: number;
  writeRefCount: number;
  knownInstructionCoverage: boolean;
  controlFlowFullyStructured: boolean;
  auditWarnings: string[];
};

export type DecompileMetadata = {
  legacySource?: string | null;
  bytecodeBase64?: string;
  engine: "rust-move-decompiler";
  fallback: false;
  verification: BytecodeVerification;
};

export type RustDecompileResponse = {
  legacySource?: string | null;
  bytecodeBase64?: string;
  packageVersion?: number;
  packageId: string;
  module: string;
  network: Network;
  source: string;
  engine: "rust-move-decompiler";
  fallback: false;
  verification: BytecodeVerification;
  linkageTable: unknown;
};
