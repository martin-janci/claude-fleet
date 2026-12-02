// Review w10-4: the accounts a switch may not land on count the org the
// session is filed under on its host, as the hub's `forbidden_accounts_on`
// does, not only the project's own org.
import { describe, it, expect, afterEach } from 'vitest';
import { accounts } from './accounts';
import { hosts } from './hosts';
import {
  forbiddenOf,
  freestLogin,
  headroomForAccount,
  STALE_ROOM_SECS,
  usedText,
  type HostLogin,
} from './account_limits';

afterEach(() => {
  accounts.set([]);
  hosts.set([]);
});

describe('forbiddenOf', () => {
  it("counts the session's org, else its host's, beside the project's own rules", () => {
    accounts.set([
      { uuid: 'personal', email: 'me@x.com', nickname: null, forbidden_org_ids: [7] } as never,
      { uuid: 'blocked-here', email: 'b@x.com', nickname: null, forbidden_project_ids: [3] } as never,
      { uuid: 'free', email: 'f@x.com', nickname: null } as never,
    ]);
    hosts.set([{ alias: 'client-box', hidden: false, org_id: 7 } as never]);
    expect(forbiddenOf({ project_id: 3, host_alias: 'elsewhere' })).toEqual(['blocked-here']);
    expect(forbiddenOf({ project_id: 3, host_alias: 'client-box' }).sort()).toEqual(['blocked-here', 'personal']);
    expect(forbiddenOf({ project_id: 3, host_alias: 'elsewhere', org_id: 7 }).sort()).toEqual(['blocked-here', 'personal']);
    // No project, no rule applies (as the hub's).
    expect(forbiddenOf({ project_id: null, host_alias: 'client-box' })).toEqual([]);
  });
});

// Review w09-9: a login a conflict names is picked after every other, and
// still picked when it is all there is.
describe('conflicted logins rank last', () => {
  const l = (profile: string, used: number, conflicted = false): HostLogin => ({
    profile,
    account_uuid: profile,
    used_pct: used,
    conflicted,
  });
  it('in the New session default', () => {
    expect(freestLogin([l('copied', 5, true), l('b', 60)])?.profile).toBe('b');
    expect(freestLogin([l('copied', 5, true)])?.profile).toBe('copied');
  });
  it('in the switch suggestion', () => {
    const own = l('own', 95);
    const h = headroomForAccount(
      { pause_at_pct: 90, chosen: own, over: true, suggestion: null, logins: [own, l('copied', 5, true), l('b', 60)] },
      'own',
    );
    expect(h.suggestion?.profile).toBe('b');
  });
});

// Review w07-6: a reading older than three hours says its age, as the phone
// does; a fresh one, or one from an older hub (no `read_at`), reads plain.
describe('usedText and the age of a reading', () => {
  const now = 1_800_000_000;
  const l = (read_at?: number | null) => ({ profile: null, account_uuid: 'a', used_pct: 40, read_at });

  it('says the age of an old reading and nothing for a fresh one', () => {
    expect(usedText(l(now - 60), now)).toBe('60% left');
    expect(usedText(l(now - STALE_ROOM_SECS), now)).toBe('60% left');
    expect(usedText(l(now - 5 * 3_600), now)).toBe('~60% left · read 5 h ago');
    expect(usedText(l(now - 4 * 86_400 - 100), now)).toBe('~60% left · read 4 d ago');
    expect(usedText(l(undefined), now)).toBe('60% left');
    expect(usedText(l(null), now)).toBe('60% left');
  });

  it('keeps "signed out" and "no reading" as they were', () => {
    expect(usedText({ profile: null, account_uuid: 'a', used_pct: 5, signed_out: true, read_at: 1 }, now)).toBe(
      'signed out',
    );
    expect(usedText({ profile: null, account_uuid: 'a', used_pct: null }, now)).toBe('no reading');
  });
});
