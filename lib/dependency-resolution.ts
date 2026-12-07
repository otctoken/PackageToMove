import type { AnalyzeResult, Network, PackageResult } from "./types";
import { skipSystemDecompilation } from "./system-addresses";

type Request = { id: string; depth: number; version?: string };
type Progress = { completed: number; discovered: number; result: AnalyzeResult };

export function highestVersion(current: string | undefined, requested: string | undefined) {
  if (requested === undefined) return current;
  if (!/^[1-9]\d*$/.test(requested) || !Number.isSafeInteger(Number(requested))) {
    throw new Error(`无效的依赖版本 ${requested}`);
  }
  return current === undefined || Number(requested) > Number(current) ? requested : current;
}

type Target = { id: string; version?: string };

function strongest(previous: Target | undefined, next: Target): Target {
  const version = highestVersion(previous?.version, next.version);
  if (previous && previous.id !== next.id && (previous.version === next.version || !previous.version || !next.version)) {
    throw new Error(`同一原始包的发布地址与版本有歧义：${previous.id} / ${next.id}`);
  }
  return previous && previous.version === version ? previous : next;
}

// Re-walk when another branch selects a different publication. Only edges
// of the reachable selected publications may determine the final choices.
export function planDependencies(root: string, lookup: (id: string) => PackageResult | undefined) {
  let choices = new Map<string, Target>();
  const seen = new Set<string>();
  while (true) {
    const wanted = new Map<string, Request>([[root, { id: root, depth: 0 }]]);
    const required = new Map<string, Target>();
    const origins = new Map<string, string>();
    const publications = new Map<string, string>();
    let truncated = false;
    for (const request of wanted.values()) {
      const parent = lookup(request.id);
      if (!parent || (request.version && request.version !== parent.version)) continue;
      for (const id of parent.dependencies) {
        const system = skipSystemDecompilation(id);
        const origin = system ? id : parent.dependencyOriginalIds?.[id] ?? id;
        if (origins.has(id) && origins.get(id) !== origin) throw new Error(`依赖 ${id} 原始包身份不一致`);
        origins.set(id, origin);
        const version = system ? undefined : parent.dependencyVersions?.[id];
        if (version !== undefined) {
          const key = `${origin}@${version}`;
          if (publications.has(key) && publications.get(key) !== id) throw new Error(`依赖 ${key} 的发布地址有歧义`);
          publications.set(key, id);
        }
        if (id === root && version && version !== lookup(root)?.version) {
          throw new Error("依赖图与固定的根包版本冲突");
        }
        const candidate = strongest(required.get(origin), { id, version });
        required.set(origin, candidate);
        const selected = choices.get(origin) ?? candidate;
        if (!wanted.has(selected.id)) {
          if (wanted.size >= 120) { truncated = true; continue; }
          wanted.set(selected.id, { ...selected, depth: request.depth + 1 });
        }
      }
    }
    if (required.size === choices.size && [...required].every(([key, t]) =>
      choices.get(key)?.id === t.id && choices.get(key)?.version === t.version)) {
      return { wanted, choices: required, truncated };
    }
    const state = JSON.stringify([...required].sort(([a], [b]) => a.localeCompare(b)));
    if (seen.has(state)) throw new Error("依赖版本选择无法稳定");
    seen.add(state);
    choices = required;
  }
}

// Recompute the reachable graph after a version change. Edges and errors belonging
// only to a superseded version must not enter the final project.
export async function resolveDependencies(rootPackage: string, network: Network,
  load: (id: string, depth: number, version?: string) => Promise<PackageResult>,
  concurrency: number, onProgress?: (p: Progress) => void, signal?: AbortSignal): Promise<AnalyzeResult> {
  const started = Date.now();
  const loaded = new Map<string, { request: Request; pkg: PackageResult }>();
  const plans = new Set<string>();
  while (true) {
    signal?.throwIfAborted();
    const { wanted, truncated } = planDependencies(rootPackage, id => loaded.get(id)?.pkg);
    const pending: Request[] = [];
    const packages: PackageResult[] = [];
    for (const request of wanted.values()) {
      const entry = loaded.get(request.id);
      if (!entry || entry.request.version !== request.version) pending.push(request);
      else packages.push({ ...entry.pkg, depth: request.depth });
    }
    packages.sort((a, b) => a.depth - b.depth || a.id.localeCompare(b.id));
    const result: AnalyzeResult = {
      rootPackage, network, packages,
      warnings: packages.flatMap(p => p.warning ? [`${p.shortId}: ${p.warning}`] : []),
      stats: {
        packageCount: packages.length,
        moduleCount: packages.reduce((n, p) => n + p.modules.length, 0),
        functionCount: packages.reduce((n, p) => n + p.modules.reduce((m, f) => m + f.functionCount, 0), 0),
        elapsedMs: Date.now() - started,
        truncated: truncated || pending.length > 0,
      },
    };
    if (packages.length) onProgress?.({ completed: packages.length, discovered: wanted.size, result });
    if (!pending.length) return result;
    // Detect cyclic version choices instead of accepting an unstable graph.
    const plan = JSON.stringify([...wanted.values()].map(r => [r.id, r.version, loaded.get(r.id)?.request.version, loaded.has(r.id)]));
    if (plans.has(plan)) throw new Error("依赖版本选择无法稳定，已停止导出");
    plans.add(plan);
    await Promise.all(pending.slice(0, concurrency).map(async request => {
      const pkg = await load(request.id, request.depth, request.version);
      if (pkg.id !== request.id || (pkg.status === "ok" && request.version && pkg.version !== request.version)) {
        throw new Error(`依赖 ${request.id} 返回的包地址或版本不匹配`);
      }
      if (request.id === rootPackage && pkg.status !== "ok") throw new Error(pkg.warning ?? "无法读取该 Package");
      loaded.set(request.id, { request, pkg });
    }));
  }
}
