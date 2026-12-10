import type { Detect, Direction, Pane } from "../terminal";

const NATIVE_DIRECTION: Record<Direction, "right" | "down"> = {
  right: "right",
  left: "right",
  down: "down",
  up: "down",
};

interface HerdrStatus {
  tab?: string | null;
  focused_pane?: string | null;
}

interface HcTerminalInfo {
  address?: string | null;
  labels?: Record<string, string | undefined> | null;
}

function bareTabId(tab: string | null | undefined): string | null {
  if (!tab) return null;
  const slash = tab.lastIndexOf("/");
  return slash >= 0 ? tab.slice(slash + 1) : tab;
}

export function isHerdrAppEnv(env: NodeJS.ProcessEnv): boolean {
  return Boolean(
    env.HC_TERMINAL_ID ||
      env.HC_TERMINAL_SOCKET ||
      env.__CFBundleIdentifier === "dev.herdr.app",
  );
}

export const herdrApp: Detect = (env, run) => {
  if (!isHerdrAppEnv(env)) return null;

  const bin = env.HERDR_APP_BIN || "herdr-app";
  const hcBin = env.HC_BIN || "hc";
  const herdr = (args: string[]) => run(bin, args);

  async function getHcPane(): Promise<Pane | null> {
    const termId = env.HC_TERMINAL_ID;
    if (!termId) return null;
    try {
      const raw = await run(hcBin, ["get", termId]);
      const parsed = JSON.parse(raw) as HcTerminalInfo;
      const tab = bareTabId(parsed.labels?.["herdr.tab"]);
      if (tab) {
        return { id: termId, tab };
      }
    } catch {
      // hc CLI unavailable or terminal has no herdr.tab label
    }
    return null;
  }

  async function getCurrentPane(): Promise<Pane | null> {
    const hcPane = await getHcPane();
    try {
      const raw = await herdr(["status"]);
      const parsed = JSON.parse(raw) as HerdrStatus;
      const statusTab = bareTabId(parsed.tab);
      if (parsed.focused_pane && statusTab) {
        // When HC_TERMINAL_ID identifies this exact pane's Herdr tab, only bind the
        // local Herdr.app focused_pane if it matches the same tab (so remote macOS hosts
        // with their own local Herdr.app window never hijack a remote tab's identity).
        if (!hcPane || statusTab === hcPane.tab) {
          return { id: parsed.focused_pane, tab: statusTab };
        }
      }
    } catch {
      // Herdr.app IPC unavailable (e.g. headless Linux host or remote SSH shell)
    }
    return hcPane;
  }

  return {
    name: "herdr-app",
    async prepare() {
      // Herdr.app renders Kitty Graphics via libghostty-vt, but herdr-core can answer
      // DA1 (\x1b[c) before a remote Herdr.app client attaches over SSH, which makes
      // probeGraphics() falsely classify remote Herdr panes as unsupported.
      if (!env.PIXEL_SKIP_GRAPHICS_CHECK) {
        env.PIXEL_SKIP_GRAPHICS_CHECK = "1";
      }
    },
    getCurrentPane,
    async split({ from, direction, command }) {
      const args = [
        "do",
        "pane.split",
        "--direction",
        NATIVE_DIRECTION[direction],
        "--argv",
        JSON.stringify(command),
      ];
      if (from.id) args.push("--pane", from.id);
      await herdr(args);
    },
    async focusPane(pane) {
      await herdr(["do", "pane.focus", "--pane", pane]);
    },
  };
};
