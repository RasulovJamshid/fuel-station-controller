import type { FpSnapshot } from "../types/api";

/** Display metadata never replaces the stable IDs used for pump commands. */
export function applyPumpLayout<T extends { fp_id: string; label: string }>(states: T[], positions?: FpSnapshot[]): T[] {
  const layout = new Map(positions?.map((position, index) => [position.fp_id, { position, index }]));
  return states
    .map((state) => {
      const configured = layout.get(state.fp_id)?.position;
      return configured ? { ...state, label: configured.label } : state;
    })
    .sort((a, b) =>
      (layout.get(a.fp_id)?.index ?? Number.MAX_SAFE_INTEGER) -
        (layout.get(b.fp_id)?.index ?? Number.MAX_SAFE_INTEGER) ||
      a.fp_id.localeCompare(b.fp_id),
    );
}
