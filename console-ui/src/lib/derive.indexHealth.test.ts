import { describe, expect, it } from 'vitest';
import { indexBanner, indexHealth } from './derive';

/** Truth table for the stage-4 repair banner (pure, node env). */
describe('indexHealth', () => {
  it('is ok when sqlite loads cleanly', () => {
    expect(indexHealth(null, false)).toBe('ok');
    expect(indexHealth(undefined, false)).toBe('ok');
  });

  it('raises the banner only on a RECORDED sqlite failure', () => {
    // serving_backend === 'json' alone is legitimate (fresh JSON right
    // after a tag-curation rebuild) — the banner keys on the error.
    expect(indexHealth('disk I/O error', false)).toBe('error');
  });

  it('an in-flight rebuild outranks the error (operator already acted)', () => {
    expect(indexHealth('disk I/O error', true)).toBe('rebuilding');
    expect(indexHealth(null, true)).toBe('rebuilding');
  });
});

describe('indexBanner', () => {
  it('waits for both repair verification and a healthy model', () => {
    expect(indexBanner(null, 'polling', undefined, null).state).toBe('rebuilding');
    expect(indexBanner('missing', 'verified', undefined, null).state).toBe('rebuilding');
    expect(indexBanner(null, 'verified', undefined, null).state).toBe('verified');
    expect(indexBanner(null, 'idle', undefined, null).state).toBe('ok');
  });

  it('reports a failed attempt separately when the previous index remains healthy', () => {
    expect(indexBanner(null, 'idle', undefined, 'write failed')).toEqual({
      state: 'failed', error: 'write failed',
    });
  });

  it('distinguishes missing, stale and unreadable indexes and prefers the latest error', () => {
    const rebuild = { running: false, last: { ok: false, exit: 0, error: 'verification failed' } };
    expect(indexBanner('missing', 'idle', rebuild, null)).toEqual({
      state: 'error', message: 'indexHealth.missing', error: 'verification failed',
    });
    expect(indexBanner('stale', 'idle', rebuild, 'start failed')).toEqual({
      state: 'error', message: 'indexHealth.stale', error: 'start failed',
    });
    expect(indexBanner('unreadable', 'idle', undefined, null)).toEqual({
      state: 'error', message: 'indexHealth.error', error: null,
    });
  });
});
