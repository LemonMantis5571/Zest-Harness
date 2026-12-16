// The Windows taskbar groups Zest's windows with a shortcut, and shows that
// shortcut's icon, only when both carry the same AppUserModelID. These checks
// keep the app's ID and both installers' shortcuts in step.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const read = (file) => readFileSync(path.join(root, file), "utf8");
const appId = read("crates/desktop/src/workspace.rs").match(/set_app_identity\("([^"]+)"/)?.[1];

test("the app sets an AppUserModelID", () => {
  assert.ok(appId, "set_app_identity not found in workspace.rs");
});

test("each MSI shortcut is plain, carries the app's ID and takes the installed exe's icon", () => {
  const wxs = read("packaging/gpui/windows/installer.wxs");
  const shortcuts = [...wxs.matchAll(/<Shortcut\b([^>]*?)(\/>|>([\s\S]*?)<\/Shortcut>)/g)];
  assert.ok(shortcuts.length >= 2, "expected the Start menu and desktop shortcuts");
  for (const [, attributes, , body = ""] of shortcuts) {
    const id = attributes.match(/Id="([^"]+)"/)?.[1];
    // An advertised shortcut's icon is kept under C:\Windows\Installer\{ProductCode},
    // which the next release's upgrade deletes, blanking any pin made from it.
    assert.doesNotMatch(attributes, /Advertise="yes"|\bIcon=/, `${id} must be a plain shortcut with no icon of its own`);
    assert.match(attributes, /Target="\[INSTALLDIR\]zest-desktop\.exe"/, `${id} must target the installed exe`);
    assert.match(body, new RegExp(`<ShortcutProperty Key="System\\.AppUserModel\\.ID" Value="${appId}"\\/>`), `${id} must carry ${appId}`);
  }
});

test("the NSIS installer tags its Start menu shortcut with the app's ID", () => {
  const nsi = read("packaging/gpui/windows/installer.nsi");
  const nsh = read("packaging/gpui/windows/app-id.nsh");
  assert.match(nsh, new RegExp(`!define ZEST_APP_ID "${appId}"`));
  assert.match(nsi, /!include "app-id\.nsh"/);
  for (const [, link] of nsi.matchAll(/CreateShortcut "([^"]+)"/g)) {
    assert.ok(nsi.includes(`!insertmacro SetZestAppId "${link}"`), `${link} is not tagged`);
  }
});
