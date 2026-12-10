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
  const herdr = (args: string[]) => run(bin, args);

  async function getCurrentPane(): Promise<Pane | null> {
    try {
      const raw = await herdr(["status"]);
      const parsed = JSON.parse(raw) as HerdrStatus;
      if (parsed.focused_pane && parsed.tab) {
        return { id: parsed.focused_pane, tab: parsed.tab };
      }
    } catch {
      // Herdr.app IPC unavailable (e.g. headless SSH shell)
    }
    return null;
  }

  return {
    name: "herdr-app",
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
