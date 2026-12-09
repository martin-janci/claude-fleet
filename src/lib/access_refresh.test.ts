// Review w70-4: a `grant:changed` frame re-reads `my_grants` once the burst
// has settled (300 ms), which is what fills who shared a live grant. A
// request-only frame does not, and the reset seam clears the pending timer.
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import { applyGrantChanges, resetAccessForTests, setMyGrants } from './access';

const grantReads = () => vi.mocked(invoke).mock.calls.filter((c) => c[0] === 'my_grants').length;

beforeEach(() => {
  vi.useFakeTimers();
  vi.mocked(invoke).mockReset();
  vi.mocked(invoke).mockResolvedValue({ person_id: 7, grants: [], requests: [] });
  resetAccessForTests();
  setMyGrants(7, []);
});
afterEach(() => {
  resetAccessForTests();
  vi.useRealTimers();
});

describe('the my_grants re-read after a grant frame', () => {
  it('reads once, 300 ms after a burst of grant frames', () => {
    applyGrantChanges([{ session_id: 1, person_id: 7, level: 'watch' }]);
    applyGrantChanges([{ session_id: 2, person_id: 7, level: 'drive' }]);
    vi.advanceTimersByTime(299);
    expect(grantReads()).toBe(0);
    vi.advanceTimersByTime(1);
    expect(grantReads()).toBe(1);
  });

  it('does not read for a request-only frame', () => {
    applyGrantChanges([{ session_id: 1, person_id: 7, level: null, request: 'watch' }]);
    vi.advanceTimersByTime(1000);
    expect(grantReads()).toBe(0);
  });

  it('the reset seam drops a pending re-read', () => {
    applyGrantChanges([{ session_id: 1, person_id: 7, level: 'watch' }]);
    resetAccessForTests();
    vi.advanceTimersByTime(1000);
    expect(grantReads()).toBe(0);
  });
});
