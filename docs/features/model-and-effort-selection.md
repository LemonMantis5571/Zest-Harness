---
title: Model and effort selection
summary: Pick a chat's model and effort from a searchable picker on the composer's model chip (or Customize > Models), and have the choice remembered per provider in each project.
paths:
  - crates/core/src/prefs.rs
  - crates/desktop/src/workspace.rs
  - crates/desktop/src/workspace/model_picker.rs
  - crates/desktop/src/native.rs
  - crates/desktop/src/native_view.rs
tests:
  - crates/desktop/src/workspace_test.rs
verify:
  - cargo test --locked --release --manifest-path crates/desktop/Cargo.toml -- workspace::model_picker::
  - cargo test -p zest-core --lib prefs::tests
  - cargo test -p zest-core --lib remembered
  - cargo test -p zest-core --lib provider::tests
  - npm run gpui:test
---

# Model and effort selection

Catalogues come from the provider drivers in
[provider-runtime](provider-runtime.md).

## Behavior

- The composer toolbar has a model chip (`choose-model`, accessible name
  "Model: <model>, <provider>") that shows the model part of the chat's
  session line and the effort, with the provider's mark (chosen by its kind
  when the id names no brand) and, in muted text, the provider's name ("Codex
  CLI", "ChatGPT", `provider_display_name`): Codex CLI and a ChatGPT account
  run the same models, so the model alone does not say which one answers. Clicking it, or sending exactly `/model`, opens the model picker
  just above the chip; it stays on the chip when the window is maximized or
  resized. Clicking the chip again,
  a click outside or Escape closes it and puts the focus back in the message
  field.
- The picker (dialog "Choose model") shows, top to bottom:
  - a header with the provider name, the current model (the provider's
    default when none is chosen) and the effort ("default effort" when unset);
  - the model's capabilities: context window, "Tools" or "Text only",
    "Vision", "No effort control" for a model without efforts; "Runs as …"
    for an alias that resolved on an earlier turn; and, in red, "Needs <CLI>
    <version> or newer; <installed> is installed. Run `<update>` to update."
    when the vendor CLI is too old for the model;
  - "Stop or finish this turn to change the model." while a turn runs, with
    every choice dimmed and inert;
  - a search field ("Search models and providers"), focused on open;
  - the list box "Model": every configured provider's models, under a heading
    with the provider's icon, name, id and a CLI tag when a vendor CLI runs
    it, and a line saying how the provider reaches its models
    (`provider_route`: "Runs the codex command on this computer, with its
    sign-in", "Your ChatGPT account, called directly by Zest", …). Rows show
    the model id, the provider's name when another provider lists the same
    model (`shared_models`, so a row still says whose it is once its heading
    has scrolled away), "default" on the provider's default model, a warning
    icon when the CLI is too old, and a check on the current model.
    "No models match your search." when nothing matches;
  - the effort track "Effort" when the current model has efforts: Default,
    then the model's efforts, as radio buttons ("Effort high"); the track
    fills up to the chosen stop;
  - "Manage providers…" (opens Customize > Providers) and "Reset to default"
    (accessible name "Reset model and effort to default"), which clears the
    chosen model and effort for the provider; it is dimmed when both are
    already unset.
- Every word typed in the search must appear in the provider's name or id,
  the model id, or the model it runs as ("anthropic opus", "6 sol"). Up and
  Down move the highlight (wrapping, and scrolling it into view), Enter picks
  the highlighted model, also on an empty search. The current model is
  highlighted when the picker opens.
- Picking a model from another provider moves the chat to that provider (or
  continues it in a copy, see below). Picking the current model again keeps
  its effort. After picking a model with efforts the picker stays open with
  the search cleared so the effort can be set; a model without efforts closes
  it.
- Customize > Models (`Panel::Settings`) shows, in order: Provider, Model,
  Reasoning effort and Tool permissions. Each choice is a button; the current
  one is marked.
- Provider buttons list every `[providers.*]` entry in the active config. Picking
  another provider for a chat with messages switches it, or continues it in a
  copy when a vendor CLI owns either side (see
  [providers-and-sign-in](providers-and-sign-in.md)); a hint above the buttons
  says so.
- Models come from `zest_core::descriptor_from_config` for the selected
  provider, so availability is decided in Rust. The current model is the
  remembered one, else the descriptor's `default_model`. Alias resolution
  ("opus → Opus 5") and the too-old-CLI warning are not shown in the desktop
  app.
- Efforts shown are the selected model's `efforts` list. A model with an empty
  list has no Reasoning effort section.
- Choices are refused while a turn is running; Customize > Models says
  "Model changes are available once the current turn finishes."
- Picking a provider clears the model and effort (provider defaults apply).
  Picking a model clears the effort. Picking an effort keeps the model.
- After a choice the chat's session line reads `provider · model · effort`,
  with "default model" / "default effort" for unset values.
- When a provider switch continues the conversation in a copy, the copy
  opens and gets the chosen model and effort.
- In the offline demo the picker says "Offline demo provider. Open a project
  to choose between its providers and models."; with no configured provider it
  says "No providers configured yet. Add one in Customize > Providers."
- The choice is sticky per provider per project in `.zest/session-state.json`
  (which also stores the project's default `approvalMode` selected under Tool
  permissions).

## How it works

1. `Chat::new` (`native.rs`) picks the provider (the thread's `provider_id`,
   else `Project::default_provider`: the config's default target, else the
   first configured provider), then loads
   `ProjectSessionState::load(root, provider)` and falls back to the default
   target's model and effort.
2. `Workspace::select_model` (`workspace.rs`) ignores the call during a turn,
   moves the chat to another provider with `switch_provider` (when that opens
   a copy, it applies the choice to the copy), writes the provider's
   model and effort with `ProjectSessionState::save` (`prefs.rs`, atomic JSON
   write), replaces `Chat.options`, and updates the chat's `session_label`.
   A save error appears as the workspace note.
3. Each turn, `Chat::agent` builds the runtime with
   `RuntimeBuilder::with_remembered_options` (`runtime.rs`) from
   `Chat.options`. A model the provider no longer lists moves to its
   `successor_model` (Codex `gpt-5.6-sol` → `gpt-6.2-sol`) or the default, with
   a notice when it is dropped, and `Chat.options` takes the model that ran so
   the chip follows.
4. The model chip and `/model` emit `ChooseModel` (`native_view.rs`). The
   workspace toggles `ComposerPopover::Model` and calls `open_model_picker`
   (`workspace/model_picker.rs`), which reads the providers' catalogues once,
   clears the search, highlights the current model and focuses the field. A
   canvas inside the chip stores its painted bounds in `Root::model_chip`
   (refreshing the window when they change); `composer_popover_overlay`
   anchors the picker to them, falling back to the click point.
5. `model_picker.rs`: `Group::new` turns each configured provider's
   descriptor into a group (an empty catalogue still lists the default model),
   `disambiguate` adds the id to names two providers share ("Anthropic
   (work)"), `rows` filters them, `initial_highlight`, `step` and `child_index` drive
   the highlight and its scrolling, and `capabilities` / `cli_warning` build
   the header lines. The field is a `Composer` with `list_nav`: Up and Down
   emit `Navigate`, Enter emits `Send` (keeping the text), Escape emits
   `Stop`. `pick_model` applies a row; the effort track and Reset call
   `select_model` directly.

## Verify

- `npm run gpui:test` (and the `cargo test` run of `workspace_test.rs`) renders
  Customize > Models, then adds two providers and drives the picker: `/model`
  opens it focused, "work haiku" narrows it to one row, Enter picks it and
  keeps the picker open for the effort, a running turn refuses a pick, picking
  the current model keeps its effort, and Escape closes it.
- `workspace::model_picker::` tests cover search, highlight, scrolling index,
  capability text and the CLI warning.
- `cargo test -p zest-core --lib prefs::tests` and `remembered` cover the
  sticky state and the legacy migration.

## Pitfalls

- The desktop once passed remembered values through the strict `with_model` /
  `with_effort` path, so a model the provider stopped listing (for example
  `gpt-5.6-sol` after the config no longer named it) refused every turn in the
  chat. `native::tests::a_model_the_provider_no_longer_lists_moves_instead_of_refusing`
  covers the fix.
- `prefs.rs` migrates only project-level legacy `last-model` / `last-effort` /
  `last-thread-id`, and only when the sticky thread belongs to the active
  provider. Reading user-level legacy files once leaked a Codex model into the
  Claude slot and made Claude unselectable.
- Current choices include GPT-6.3 Astra (default), GPT-6.2 Sol, GPT-6.2 Astra,
  GPT-6.1 Terra, GPT-6.1 Sol, GPT-6 Astra, GPT-6 Sol, GPT-6 Luna and GPT-5.6
  Luna on both Codex transports, and Claude
  Opus 5.5, Fable 5.2, Sonnet 5.5, Haiku 5.5, Mythos 5.2 and Fable 5.1 on the
  native API and as Claude Code's built-in ids (its bare aliases are offered
  only when configured; see [cli-agent-providers](cli-agent-providers.md)). A
  saved or configured default alias that is no longer offered migrates to its
  explicit successor; a configured alias still in the catalogue is retained.
  The builtin Codex list no longer offers retired GPT-5.4 or GPT-5.5 choices,
  nor GPT-5.6 Sol and Terra, which the Codex CLI hides and upgrades to GPT-6.2
  Sol and GPT-6.1 Terra; a configured model allow-list remains authoritative.
