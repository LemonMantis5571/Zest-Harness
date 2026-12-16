import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const driver = path.join(path.dirname(fileURLToPath(import.meta.url)), "gpui-control.ps1");

// Ask the driver's Test-TurnEnded about each case, in one PowerShell process.
function turnEnded(cases) {
  const script = [
    ". $env:ZEST_DRIVER -Command none -AppPid 0",
    "$cases = $env:ZEST_CASES | ConvertFrom-Json",
    "ConvertTo-Json -Compress -InputObject @($cases | ForEach-Object { [bool](Test-TurnEnded $_.before $_.state $_.sawRunning) })",
  ].join("; ");
  const result = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script], {
    encoding: "utf8",
    env: { ...process.env, ZEST_DRIVER: driver, ZEST_CASES: JSON.stringify(cases) },
    windowsHide: true,
  });
  assert.equal(result.status, 0, result.stderr);
  return JSON.parse(result.stdout.trim());
}

const windowFull = (lastMessage, turnRunning = false) => ({ turnRunning, messageCount: 7, lastMessage });

test("send counts a turn as ended in a chat longer than the visible rows", { skip: process.platform !== "win32" && "drives Windows PowerShell" }, () => {
  const before = windowFull("Zest: Offline reply. This conversation has 7 wire messages.");
  const [ended, notStarted, running, sameReplySeenRunning, caseOnly] = turnEnded([
    // The count stays at the window size, but the last row is the new reply.
    { before, state: windowFull("Zest: Offline reply. This conversation has 9 wire messages."), sawRunning: false },
    // Send was pressed, but the turn has not started yet.
    { before, state: before, sawRunning: false },
    { before, state: windowFull("You: Message 5", true), sawRunning: true },
    // The reply reads the same as the one before it, but the turn was seen running.
    { before, state: before, sawRunning: true },
    { before, state: windowFull("ZEST: OFFLINE REPLY. THIS CONVERSATION HAS 7 WIRE MESSAGES."), sawRunning: false },
  ]);
  assert.equal(ended, true);
  assert.equal(notStarted, false);
  assert.equal(running, false);
  assert.equal(sameReplySeenRunning, true);
  assert.equal(caseOnly, true);
});
