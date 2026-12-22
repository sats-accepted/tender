// Spec 01, The web bridge: the resources events have named since the page opened, newest first,
// each once; what each now is comes from its read, never from the event.

export interface Entry {
  readonly path: string;
  readonly name: string;
}

/** `entries` with `path` first, named by its latest event. */
export function noted(entries: readonly Entry[], path: string, name: string): readonly Entry[] {
  return [{ path, name }, ...entries.filter((entry) => entry.path !== path)];
}
