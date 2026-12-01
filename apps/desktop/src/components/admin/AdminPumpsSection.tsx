import { useCallback, useEffect, useRef, useState } from "react";
import { ArrowDown, ArrowUp } from "lucide-react";
import { useTranslation } from "react-i18next";
import type { FpSnapshot, SiteSnapshot } from "../../types/api";
import { useAppStore } from "../../store";

interface Props {
  token: string;
  onMessage: (message: string) => void;
  onError: (message: string) => void;
}

const buttonCls = "rounded-lg border border-border-primary bg-bg-secondary p-2 text-text-primary hover:bg-bg-tertiary disabled:cursor-not-allowed disabled:opacity-40";

export function AdminPumpsSection({ token, onMessage, onError }: Props) {
  const { t } = useTranslation();
  const setSiteSnapshot = useAppStore((s) => s.setSiteSnapshot);
  const [saved, setSaved] = useState<FpSnapshot[]>([]);
  const [draft, setDraft] = useState<FpSnapshot[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const { invoke } = await import("@tauri-apps/api/core");
      const snapshot = await invoke<SiteSnapshot>("get_site_config");
      setSaved(snapshot.positions);
      setDraft(snapshot.positions);
    } catch (e) {
      onErrorRef.current(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => { void load(); }, [load]);

  const dirty = draft.some((pump, index) =>
    pump.fp_id !== saved[index]?.fp_id || pump.label.trim() !== saved[index]?.label,
  );
  const invalid = draft.some((pump) => !pump.label.trim());

  const move = (index: number, offset: number) => {
    setDraft((current) => {
      const target = index + offset;
      if (target < 0 || target >= current.length) return current;
      const next = [...current];
      [next[index], next[target]] = [next[target], next[index]];
      return next;
    });
  };

  const save = async () => {
    setBusy(true);
    try {
      const { invoke } = await import("@tauri-apps/api/core");
      const snapshot = await invoke<SiteSnapshot>("admin_save_pump_layout", {
        token,
        positions: draft.map(({ fp_id, label }) => ({ fp_id, label: label.trim() })),
      });
      setSaved(snapshot.positions);
      setDraft(snapshot.positions);
      setSiteSnapshot(snapshot);
      onMessage(t("admin.pumps.savedMsg"));
    } catch (e) {
      onError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section id="admin-pumps" className="scroll-mt-14 rounded-2xl border border-border-primary/80 bg-bg-card/80 p-6 shadow-card">
      <h2 className="text-lg font-bold text-text-primary">{t("admin.pumps.title")}</h2>
      <p className="mb-4 mt-1 text-sm text-text-secondary">{t("admin.pumps.description")}</p>
      {loading ? (
        <p role="status" className="text-sm text-text-muted">{t("admin.pumps.loading")}</p>
      ) : draft.length === 0 ? (
        <button type="button" onClick={() => void load()} className={buttonCls}>{t("admin.pumps.reload")}</button>
      ) : (
        <>
          <ol className="space-y-3">
            {draft.map((pump, index) => (
              <li key={pump.fp_id} className="flex items-center gap-3 rounded-xl border border-border-primary/60 bg-bg-secondary/40 p-3">
                <span className="w-7 shrink-0 text-center text-sm font-semibold tabular-nums text-text-muted">{index + 1}</span>
                <div className="min-w-0 flex-1">
                  <label htmlFor={`pump-name-${pump.fp_id}`} className="mb-1 block text-xs font-medium text-text-secondary">
                    {t("admin.pumps.name")}
                    <span className="ml-2 text-text-muted">{pump.fp_id} · {t("admin.pumps.address", { address: pump.address_byte })}</span>
                    {!pump.active && <span className="ml-2 text-accent-amber">{t("admin.pumps.inactive")}</span>}
                  </label>
                  <input
                    id={`pump-name-${pump.fp_id}`}
                    value={pump.label}
                    maxLength={80}
                    disabled={busy}
                    aria-invalid={!pump.label.trim()}
                    onChange={(event) => {
                      const label = event.target.value;
                      setDraft((current) => current.map((row) => row.fp_id === pump.fp_id ? { ...row, label } : row));
                    }}
                    className="w-full rounded-lg border border-border-primary bg-bg-secondary px-3 py-2 text-sm text-text-primary focus:border-accent-blue focus:outline-none"
                  />
                </div>
                <div className="flex shrink-0 flex-col gap-1 sm:flex-row">
                  <button type="button" disabled={busy || index === 0} onClick={() => move(index, -1)} className={buttonCls} aria-label={t("admin.pumps.moveUp", { name: pump.label || pump.fp_id })} title={t("admin.pumps.moveUp", { name: pump.label || pump.fp_id })}>
                    <ArrowUp size={18} aria-hidden="true" />
                  </button>
                  <button type="button" disabled={busy || index === draft.length - 1} onClick={() => move(index, 1)} className={buttonCls} aria-label={t("admin.pumps.moveDown", { name: pump.label || pump.fp_id })} title={t("admin.pumps.moveDown", { name: pump.label || pump.fp_id })}>
                    <ArrowDown size={18} aria-hidden="true" />
                  </button>
                </div>
              </li>
            ))}
          </ol>
          {invalid && <p role="alert" className="mt-3 text-sm text-accent-red">{t("admin.pumps.nameRequired")}</p>}
          <div className="mt-4 flex flex-wrap items-center gap-3">
            <button type="button" disabled={busy || !dirty || invalid} onClick={() => void save()} className="rounded-lg bg-accent-blue px-4 py-2 text-sm font-semibold text-white hover:opacity-90 disabled:opacity-40">
              {t(busy ? "admin.pumps.saving" : "admin.pumps.save")}
            </button>
            <button type="button" disabled={busy || !dirty} onClick={() => setDraft(saved)} className={`${buttonCls} px-4 text-sm`}>{t("admin.pumps.discard")}</button>
            <button type="button" disabled={busy || dirty} onClick={() => void load()} className="text-sm text-text-secondary hover:text-text-primary disabled:opacity-40">{t("admin.pumps.reload")}</button>
          </div>
        </>
      )}
    </section>
  );
}
