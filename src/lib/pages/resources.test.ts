// `buildArgs`: what an action sends for its form's values.
import { describe, it, expect } from 'vitest';
import { buildArgs, type ActionSpec } from './resources';

const action = (over: Partial<ActionSpec>): ActionSpec =>
  ({ id: 'x', label: 'X', command: 'x', envelope: 'args', report: false, params: [], bind: [], ...over }) as ActionSpec;

describe('buildArgs', () => {
  const assignHost = action({
    params: [{ name: 'host', label: 'Host', required: true, type: 'options', source: 'hosts' }],
    bind: [
      ['host_alias', { from: 'param', name: 'host' }],
      ['org_id', { from: 'record', name: 'id' }],
    ],
  });
  const assignTracker = action({
    params: [{ name: 'tracker', label: 'Tracker', required: true, type: 'options', source: 'trackers' }],
    bind: [['tracker_id', { from: 'param', name: 'tracker' }]],
  });

  // Review w29-8: a host alias, org, device or catalog name of digits is a
  // name, and its command takes a string.
  it('a picked name that is all digits stays a string', () => {
    expect(buildArgs(assignHost, { id: 3 }, null, { host: '42' })).toEqual({ host_alias: '42', org_id: 3 });
    const org = action({
      params: [{ name: 'org', label: 'Org', required: false, type: 'options', source: 'orgs' }],
      bind: [['org', { from: 'param', name: 'org' }]],
    });
    expect(buildArgs(org, null, null, { org: '2026' })).toEqual({ org: '2026' });
    expect(buildArgs(org, null, null, { org: '' })).toEqual({ org: null });
  });

  it('a picked tracker is sent as its numeric id', () => {
    expect(buildArgs(assignTracker, null, null, { tracker: '7' })).toEqual({ tracker_id: 7 });
  });
});
