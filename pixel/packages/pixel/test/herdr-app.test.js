const assert = require("node:assert/strict");
const { test } = require("node:test");

const { checkTerminal, detect } = require("../dist/terminal/index.js");
const { inferHeadlessLinuxDisplayScale } = require("../dist/terminal/terminals/herdr-app.js");

function recorder(exec) {
  const commands = [];
  const run = async (bin, args) => {
    const command = [bin, ...args].join(" ");
    commands.push(command);
    const output = exec[command];
    if (output === undefined) throw new Error(`nothing recorded for: ${command}`);
    return output;
  };
  return { run, commands };
}

test("herdr-app prepare skips premature herdr-core DA1 probe without breaking other terminals", async () => {
  const env = { HC_TERMINAL_ID: "t168", HC_TERMINAL_SOCKET: "/run/user/1000/herdr-core/default.sock" };
  const terminal = detect(env, async () => "");
  assert.equal(terminal?.name, "herdr-app");
  assert.equal(env.PIXEL_SKIP_GRAPHICS_CHECK, undefined);

  const checked = await checkTerminal(terminal, env);
  assert.equal(checked.graphics, "supported");
  assert.equal(env.PIXEL_SKIP_GRAPHICS_CHECK, "1");
});

test("herdr-app falls back to hc get herdr.tab on headless Linux hosts", async () => {
  const env = { HC_TERMINAL_ID: "t145" };
  const { run } = recorder({
    "hc get t145": JSON.stringify({
      address: "t145",
      labels: {
        "herdr.space": "spec04e74a1569bc8828baa646ffd33857",
        "herdr.tab": "tbb4c0ce8c7beb2e67ecd86e6a796a7297",
      },
    }),
  });
  const terminal = detect(env, run);
  const pane = await terminal.getCurrentPane({ tty: null, cwd: "/home/alex" });
  assert.deepEqual(pane, { id: "t145", tab: "tbb4c0ce8c7beb2e67ecd86e6a796a7297" });
});

test("herdr-app prefers hc get tab when remote macOS host has a different local Herdr.app tab focused", async () => {
  const env = { HC_TERMINAL_ID: "t88" };
  const { run } = recorder({
    "hc get t88": JSON.stringify({
      address: "t88",
      labels: { "herdr.tab": "tbRemoteViewerTab" },
    }),
    "herdr-app status": JSON.stringify({
      tab: "tbLocalMbpWindowTab",
      focused_pane: "pnLocalMbpPane",
    }),
  });
  const terminal = detect(env, run);
  const pane = await terminal.getCurrentPane({ tty: null, cwd: "/Users/alex" });
  assert.deepEqual(pane, { id: "t88", tab: "tbRemoteViewerTab" });
});

test("herdr-app uses Herdr.app GPUI pane ID when herdr-app status matches hc get tab", async () => {
  const env = { HC_TERMINAL_ID: "t13s" };
  const { run } = recorder({
    "hc get t13s": JSON.stringify({
      address: "t13s",
      labels: { "herdr.tab": "tb99c58c79b563718c86e73f52655a7435" },
    }),
    "herdr-app status": JSON.stringify({
      tab: "tb99c58c79b563718c86e73f52655a7435",
      focused_pane: "pnActiveGpuiPane",
    }),
  });
  const terminal = detect(env, run);
  const pane = await terminal.getCurrentPane({ tty: null, cwd: "/Users/alex" });
  assert.deepEqual(pane, { id: "pnActiveGpuiPane", tab: "tb99c58c79b563718c86e73f52655a7435" });
});

test("herdr-app infers 2x HiDPI scale on headless Linux when attached Herdr client reports Retina cells", () => {
  assert.equal(inferHeadlessLinuxDisplayScale({ width: 4256, height: 2576 }, 92), "2");
  assert.equal(inferHeadlessLinuxDisplayScale({ width: 2880, height: 1800 }, 75), "2");
  assert.equal(inferHeadlessLinuxDisplayScale({ width: 1920, height: 1080 }, 60), null);
  assert.equal(inferHeadlessLinuxDisplayScale(null, 92), null);
});
