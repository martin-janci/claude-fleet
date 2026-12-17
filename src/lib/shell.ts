// POSIX single-quoting for a command a person pastes into a shell: the one
// copy on the frontend (review w20-9; the backend's is `fleet_core::shell::quote`).

/** Single-quoted, always. */
export function shqAlways(s: string): string {
  return `'${s.replace(/'/g, `'\\''`)}'`;
}

/** Bare when `s` is made only of characters no shell reads, quoted
 *  otherwise. A leading `=` is quoted too: zsh (the macOS shell) expands
 *  `=word` to the path of the command `word`. A leading `-` stays bare:
 *  quotes do not stop a program reading it as an option (the shell removes
 *  them), so a caller whose value can start with one puts `--` before it. */
export function shq(s: string): string {
  return /^[A-Za-z0-9_.@%+:,/-][A-Za-z0-9_.@%+=:,/-]*$/.test(s) ? s : shqAlways(s);
}
