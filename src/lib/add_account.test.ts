import { describe, it, expect } from 'vitest';
import { deviceCode, expiryLine, linkMinutes, loginRemovedToast, LOGIN_LINK_MINUTES } from './add_account';

describe('the login pane\'s device code and link expiry (M15 G7.12)', () => {
  it('reads a one-time code the pane shows, and none when it shows none', () => {
    expect(deviceCode('Open https://x/device\nEnter this one-time code: abcd-1234\n')).toBe('ABCD-1234');
    expect(deviceCode('Paste code here if prompted >')).toBeNull();
    expect(deviceCode(undefined)).toBeNull();
  });

  it('takes the expiry the pane states, else ten minutes', () => {
    expect(linkMinutes('The code expires in 15 minutes')).toBe(15);
    expect(linkMinutes('Paste code here')).toBe(LOGIN_LINK_MINUTES);
  });

  it('counts down from when the link showed, then says it expired', () => {
    const at = 1_000_000;
    expect(expiryLine(at, 10, at + 60_000)).toEqual({ text: 'The link expires in 9 min.', expired: false });
    expect(expiryLine(at, 10, at + 10 * 60_000).expired).toBe(true);
  });
});

// Review w48-5: sessions that started under a login while it went are named.
describe('loginRemovedToast', () => {
  it('is a plain note for a clean remove, a warning naming the sessions otherwise', () => {
    expect(loginRemovedToast('mac', 'work', { started_meanwhile: [] })).toEqual({
      kind: 'info',
      message: 'Profile work removed from mac.',
    });
    expect(loginRemovedToast('mac', 'work', {})).toMatchObject({ kind: 'info' });
    expect(loginRemovedToast('mac', 'work', { started_meanwhile: ['s7'] })).toEqual({
      kind: 'warning',
      message: 'Profile work removed from mac; s7 started under it meanwhile and needs Switch account.',
    });
    expect(loginRemovedToast('mac', 'work', { started_meanwhile: ['s7', 's8'] }).message).toContain('s7, s8 started under it meanwhile and need Switch');
  });
});
