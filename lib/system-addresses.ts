/** User-requested exclusion range, not a claim that every ID is a package.
 * 0x5..0x8 are singleton objects; 0x4 has no assumed package mapping.
 */
export function skipSystemDecompilation(id: string): boolean {
  return /^0x0*[1-8]$/i.test(id);
}

const frameworkDirectories = {
  std: "move-stdlib", sui: "sui-framework", sui_system: "sui-system",
} as const;
const frameworkPackages = new Map<string, keyof typeof frameworkDirectories>([
  ["0x1", "std"], ["0x2", "sui"], ["0x3", "sui_system"],
]);

// Only these excluded packages use the pinned build framework. Bridge and
// DeepBook participate in exact on-chain version selection and reconstruction.
export function frameworkPackageName(id: string) {
  return frameworkPackages.get(id.toLowerCase().replace(/^0x0+/, "0x"));
}

// Build profile for both export modes. The target network still supplies
// publication identities; its linkage version is not a Git revision.
export const buildFramework = {
  release: "testnet-v1.84.0",
  revision: "9dc25070cf2ed18bcda1ebb095f39708638195a8",
  repository: "https://github.com/MystenLabs/sui.git",
} as const;

export function frameworkDependency(name: keyof typeof frameworkDirectories): string {
  const directory = frameworkDirectories[name];
  return `${name} = { git = "${buildFramework.repository}", subdir = "crates/sui-framework/packages/${directory}", rev = "${buildFramework.revision}" }`;
}
