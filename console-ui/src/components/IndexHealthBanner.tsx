/** Live portal only. A repair is complete once the server has verified
 * the new search index and a fresh model poll clears the warning. */
import { useEffect, useState } from 'react';
import { useI18n } from '../i18n';
import { indexBanner, repairFailure, type RepairPhase } from '../lib/derive';
import { fetchIndexRebuildStatus, startIndexRebuild } from '../lib/api';
import { useModel } from '../model';

const POLL_MS = 2_000;

export default function IndexHealthBanner() {
  const { t } = useI18n();
  const { model } = useModel();
  const [phase, setPhase] = useState<RepairPhase>('idle');
  const [failure, setFailure] = useState<string | null>(null);
  const [retrying, setRetrying] = useState(false);
  const issue = model?.search_index_issue ?? model?.sqlite_error;
  const serverRunning = model?.index_rebuild?.running ?? false;
  const busy = model?.ops?.last_run?.status === 'running';
  const banner = indexBanner(issue, phase, model?.index_rebuild, failure);

  useEffect(() => {
    if (phase !== 'polling' && !(phase === 'idle' && serverRunning)) return;
    let cancelled = false;
    let timer: number;
    const poll = async () => {
      try {
        const status = await fetchIndexRebuildStatus();
        if (cancelled) return;
        setRetrying(false);
        if (!status.running) {
          if (status.last?.ok === true) {
            setFailure(null);
            setPhase('verified');
          } else {
            setFailure(repairFailure(status.last));
            setPhase('idle');
          }
          window.dispatchEvent(new Event('ovp:model-refresh'));
          return;
        }
      } catch {
        if (cancelled) return;
        setRetrying(true);
      }
      timer = window.setTimeout(poll, POLL_MS);
    };
    timer = window.setTimeout(poll, POLL_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [phase, serverRunning]);

  useEffect(() => {
    if (phase !== 'verified') return;
    const timer = window.setTimeout(() => setPhase('idle'), 5_000);
    return () => window.clearTimeout(timer);
  }, [phase]);

  useEffect(() => {
    if (banner.state !== 'failed') return;
    const timer = window.setTimeout(() => setFailure(null), 10_000);
    return () => window.clearTimeout(timer);
  }, [banner.state, failure]);

  const start = async () => {
    setFailure(null);
    setRetrying(false);
    setPhase('starting');
    try {
      await startIndexRebuild();
      setPhase('polling');
    } catch (e) {
      setFailure(e instanceof Error ? e.message : String(e));
      setPhase('idle');
      window.dispatchEvent(new Event('ovp:model-refresh'));
    }
  };

  if (banner.state === 'failed') {
    return (
      <div className="index-health warn" role="alert">
        {t('indexHealth.rebuildFailed', { err: banner.error })}
      </div>
    );
  }
  if (banner.state === 'error') {
    const { message, error } = banner;
    return (
      <div className="index-health warn" role="alert">
        <span>
          {t(message)} {busy && t('indexHealth.busy')}
          {error && <span className="index-health-detail">{t('indexHealth.rebuildFailed', { err: error })}</span>}
        </span>
        <button type="button" disabled={busy} onClick={start}>{t('indexHealth.rebuild')}</button>
      </div>
    );
  }
  if (banner.state === 'verified') {
    return <div className="index-health ok" role="status">{t('indexHealth.rebuildDone')}</div>;
  }
  if (banner.state === 'rebuilding') {
    return (
      <div className="index-health warn" role="status">
        {t(retrying ? 'indexHealth.retrying' : 'indexHealth.rebuilding')}
      </div>
    );
  }
  return null;
}
