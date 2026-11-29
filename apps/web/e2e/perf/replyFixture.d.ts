// The benchmark reply, split out of streamFixture.js so the renderer test can
// import it without the SSE fixture's mock-server imports. tsc resolves this
// declaration for that import; e2e/ itself is excluded from the build.
export const END_MARKER: string;
export function buildReply(sections?: number): string;
