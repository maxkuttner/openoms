// The running OMS version against the version this page was built with.

export type VersionView = { label: string; stale: boolean };

/** What the top bar shows: the server's version, and whether this tab runs an
 *  older build than the server (it was upgraded under an open tab). Unknown
 *  server version (old server, or not answered yet) → the page's own build. */
export function versionView(server: string | null, build: string): VersionView {
  const v = server ?? build;
  return { label: `v${v}`, stale: server !== null && build !== "dev" && server !== build };
}
