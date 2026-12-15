// Default order of projects and connections, used wherever the app lists them.
import type { ConnColor } from "@/api";

/** Case-insensitive natural compare, so "db2" sorts before "db10". */
export function compareNames(a: string, b: string): number {
  return a.localeCompare(b, undefined, { sensitivity: "base", numeric: true });
}

// Environment is not stored; it follows the color of the presets in ConnectionModal (Local, Staging, Production).
const ENV_RANK: Partial<Record<string, number>> = { blue: 0, green: 1, red: 2 };

/** Local, Staging, Production, then every other color. */
export function envRank(color: ConnColor | string): number {
  return ENV_RANK[color] ?? 3;
}

/** Environment first, then name. */
export function compareConnections(a: { color: string; name: string }, b: { color: string; name: string }): number {
  return envRank(a.color) - envRank(b.color) || compareNames(a.name, b.name);
}

/** Projects A-Z, or by sortOrder once the user has reordered them. Returns a new array. */
export function sortProjects<T extends { name: string; sortOrder: number }>(list: readonly T[], custom: boolean): T[] {
  return [...list].sort(custom ? (a, b) => a.sortOrder - b.sortOrder || compareNames(a.name, b.name) : (a, b) => compareNames(a.name, b.name));
}

/** Connections by environment and name, or by sortOrder once the user has dragged them. Returns a new array. */
export function sortConnections<T extends { color: string; name: string; sortOrder: number }>(list: readonly T[], custom: boolean): T[] {
  return [...list].sort(custom ? (a, b) => a.sortOrder - b.sortOrder || compareNames(a.name, b.name) : compareConnections);
}
