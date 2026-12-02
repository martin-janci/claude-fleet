import { invoke } from '@tauri-apps/api/core';

export interface IpcError {
  code: string;
  message: string;
  details?: unknown;
}

export type Result<T> = { ok: true; value: T } | { ok: false; error: IpcError };

export async function invokeCmd<T>(
  cmd: string,
  args?: Record<string, unknown>,
): Promise<Result<T>> {
  try {
    const value = await invoke<T>(cmd, args);
    return { ok: true, value };
  } catch (raw) {
    const error = toIpcError(raw);
    // Only a timed-out MUTATION leaves an unknown outcome worth a fleet-wide
    // re-fetch, and only the backend knows which calls those are: it marks
    // them `details.outcome_unknown` (`backend::remote::call_text`). A
    // timed-out READ changed nothing on the hub, and broadcasting for one
    // would amplify: the refresh this event triggers is itself two routed
    // reads, each of which can time out and broadcast again.
    // A connection that dropped after the request went out is marked the
    // same way (`E_HUB_UNREACHABLE`, review w49-1); a failure to connect is
    // not, so a hub that is down does not broadcast.
    if (
      (error.code === 'E_HUB_TIMEOUT' || error.code === 'E_HUB_UNREACHABLE') &&
      (error.details as { outcome_unknown?: unknown } | null | undefined)?.outcome_unknown ===
        true &&
      typeof window !== 'undefined'
    ) {
      // The hub may have done it anyway: whoever owns the lists re-fetches.
      window.dispatchEvent(new CustomEvent('fleet:outcome-unknown', { detail: { cmd } }));
    }
    return { ok: false, error };
  }
}

let _callIdCounter = 1;
function nextCallId(): number {
  return _callIdCounter++;
}

/**
 * Like `invokeCmd`, but takes an optional `AbortSignal` for cancellation. The
 * helper mints a monotonic frontend `call_id`, injects it into the command's
 * `args`, and on abort fires a `cancel_command` IPC (payload `{ callId }`) fire-and-forget.
 * The backend's command handler is expected to register the token under the
 * same `call_id` in the `CancellationRegistry`.
 *
 * The function returns the underlying invoke `Result<T>`. If the signal was
 * already aborted before the call, returns `Err({ code: 'E_CANCELLED' })`
 * synchronously without invoking.
 */
export async function invokeCmdAbortable<T>(
  cmd: string,
  args: Record<string, unknown>,
  signal?: AbortSignal,
): Promise<Result<T>> {
  if (signal?.aborted) {
    return { ok: false, error: { code: 'E_CANCELLED', message: 'aborted before invoke' } };
  }
  const call_id = nextCallId();
  // Inject call_id into the args wrapper. The IPC convention in this codebase
  // is { args: { ...fields } } — we merge call_id into that inner object.
  const baseArgs = (args.args as Record<string, unknown> | undefined) ?? {};
  const fullArgs = { args: { ...baseArgs, call_id } };

  let onAbort: (() => void) | undefined;
  if (signal) {
    onAbort = () => {
      // Fire-and-forget. `cancel_command` takes `call_id: u64` as a bare
      // TOP-LEVEL Tauri parameter, and tauri-macros camelCases top-level
      // argument names by default, so the key on the wire must be `callId`.
      // (A snake_case `call_id` fails to deserialize and the cancel silently
      // does nothing.) Fields INSIDE an `args` struct stay snake_case (serde).
      void invokeCmd('cancel_command', { callId: call_id }).catch(() => undefined);
    };
    signal.addEventListener('abort', onAbort, { once: true });
  }

  try {
    return await invokeCmd<T>(cmd, fullArgs);
  } finally {
    if (signal && onAbort) {
      signal.removeEventListener('abort', onAbort);
    }
  }
}

export function toIpcError(raw: unknown): IpcError {
  if (raw && typeof raw === 'object' && 'code' in raw && 'message' in raw) {
    const r = raw as { code: unknown; message: unknown; details?: unknown };
    if (typeof r.code === 'string' && typeof r.message === 'string') {
      return { code: r.code, message: r.message, details: r.details };
    }
  }
  if (raw instanceof Error) {
    return { code: 'E_UNKNOWN', message: raw.message };
  }
  return { code: 'E_UNKNOWN', message: String(raw) };
}
