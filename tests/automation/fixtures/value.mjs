export const value = 'from the module';
globalThis.moduleRuns = (globalThis.moduleRuns ?? 0) + 1;
