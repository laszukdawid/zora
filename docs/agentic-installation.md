# Installing Zora (guide for an AI agent)

This guide is for a coding agent installing Zora on someone's Mac. Follow the steps in order and check each result
before moving on. A few steps need the person at the keyboard (permission dialogs, speaking a test phrase): stop and
ask them when you get there. Don't skip a check because the previous step printed no error.

This page describes the code on `main`, which can be ahead of the latest release. If the release you install is
v0.2.0, follow [its own copy of this guide](https://github.com/laszukdawid/zora/blob/v0.2.0/docs/agentic-installation.md)
instead: its config file and `path` handling differ.

Throughout, `Z` is the folder with Zora's command-line tools:

```bash
Z=/Applications/Zora.app/Contents/MacOS
```

## 1. Ask the person

Ask these before you start, and keep the answers for later steps:

1. **Project folder.** Where should the coding agent work? It runs there and can change files, so a folder under
   version control is best.
2. **Coding agent.** Claude Code (`claude`), Codex (`codex`), Pi (`pi`), Google Antigravity (`agy`), or another command-line agent (for
   example `opencode run {prompt}`)? It must already be installed and signed in.
3. **Dictation app.** Do they use a push-to-talk dictation app (TypeWhisper, Superwhisper, macOS Dictation…)? Zora
   holds back while it is dictating, so it needs to know which one.
4. **Claude Code only:** may it edit files without asking? If yes, you'll set `permissionMode` to `acceptEdits`.
5. **Claude Code only: hands-free desktop helper?** Besides coding, Zora can open apps and web pages, read Notion
   and draft Slack messages, for when the person is away from the keyboard. If yes, do step 11.

## 2. Check the Mac

```bash
uname -m                 # must print arm64 (Apple Silicon)
sw_vers -productVersion  # must be 26.0 or later
command -v <agent>       # e.g. command -v codex; note the folder it prints
```

If any check fails, stop and tell the person. Zora needs Apple Silicon and macOS 26 for Apple's on-device speech
model.

## 3. Download and verify

Get the latest `Zora-<version>.dmg` and its `.sha256` from <https://github.com/laszukdawid/zora/releases/latest>.
With the GitHub CLI:

```bash
dl=$(mktemp -d)
gh release download --repo laszukdawid/zora --pattern 'Zora-*.dmg*' --dir "$dl"
(cd "$dl" && shasum -a 256 -c Zora-*.dmg.sha256)   # must print OK
```

Without `gh`, download both files from the release page into a new, empty folder and run the same `shasum` line.

## 4. Copy the app into Applications

If Zora is already installed and running, step 12 restarts it. Then:

```bash
vol=$(hdiutil attach -nobrowse -readonly "$dl"/Zora-*.dmg | awk -F'\t' '/\/Volumes\//{print $NF}')
rm -rf /Applications/Zora.app
ditto "$vol/Zora.app" /Applications/Zora.app
hdiutil detach "$vol"
spctl -a -vv /Applications/Zora.app   # must say "accepted" and "Notarized Developer ID"
```

The app is notarized and stapled, so macOS opens it without warnings.

## 5. Run setup (needs the person)

Tell the person that macOS is about to ask for **microphone** and **notification** access, and that they should
click **Allow** on both. Then run:

```bash
"$Z/zora" setup --project "<project folder>"
```

Setup also downloads Apple's speech model for the configured language, which can take a few minutes. It exits 0
when the config has no problems. It writes the config to `~/.config/zora/config.yaml`. Any `config:` lines it
prints are problems to fix in the steps below.

## 6. Choose the coding agent

Claude Code is the default. For another agent:

```bash
"$Z/zorad" settings set '{"harness": "codex"}'
"$Z/zorad" settings set '{"harness": "pi"}'
"$Z/zorad" settings set '{"harness": "agy"}'
"$Z/zorad" settings set '{"harness": "custom", "customCommand": "opencode run {prompt}"}'
```

Each prints the settings as JSON. `problems` must be empty (`"problems": []`). For a custom command, the spoken task
goes where `{prompt}` is, or at the end. It runs without a shell, so quote words that contain spaces.

What each agent may do:

- **Claude Code** follows its own permission settings. Nobody is there to approve a prompt, so anything it would ask
  about is refused. If the person said yes in step 1, set `permissionMode` (step 7).
- **Codex** runs with `--sandbox workspace-write`: it can edit the project folder and its commands run in Codex's
  sandbox. The project folder must be inside a Git repository.
- **Pi** has no permission prompts or sandbox: it runs whatever it decides to. Make sure the person knows this.

Zora refuses to start with flags that skip an agent's permission checks (for example
`--dangerously-skip-permissions`, `bypassPermissions`, `--yolo`). Don't add them.

## 7. Edit the config file where needed

These settings have no `zorad settings` command, so edit `~/.config/zora/config.yaml` with `yq` (`brew install yq`;
its expressions are jq's). Replace the file
with `cat >` rather than `mv`, so it keeps its private permissions:

```bash
cfg=~/.config/zora/config.yaml
edit() { yq "$@" "$cfg" > "$cfg.new" && cat "$cfg.new" > "$cfg" && rm "$cfg.new"; }
```

**The agent's folder needs nothing.** Zora searches the `path` setting first, then every folder on the person's
login shell `PATH` (what `"$SHELL" -ilc 'echo $PATH'` prints). An agent found by `command -v <agent>` in a new
terminal is found by Zora too, including one installed with npm under nvm, fnm or volta, along with its `node`. Edit
`path` only for an agent that a new terminal can't find.

**Claude Code edits (if the person agreed):**

```bash
edit '.harnesses.claude.permissionMode = "acceptEdits"'
```

**Dictation app.** The default is TypeWhisper (`com.typewhisper.mac`). For another push-to-talk app, add its bundle
ID:

```bash
id=$(osascript -e 'id of app "Superwhisper"')
id="$id" edit '.dictation.bundleIDs += [strenv(id)]'
```

Afterwards, `"$Z/zorad" settings` must still show `"problems": []`.

## 8. Check the agent runs the way Zora runs it

From the project folder, run the same command Zora will run, with a tiny prompt. This catches a missing login or a
folder that isn't a Git repository:

```bash
cd "<project folder>"
claude -p "Reply with exactly: OK" --output-format text
codex exec --sandbox workspace-write -- "Reply with exactly: OK"
pi -p "Reply with exactly: OK"
agy --output-format text -p "Reply with exactly: OK"
```

Run only the line for the chosen agent (for a custom command, its own line). It should print `OK`. If it asks to
log in or fails, have the person fix that in the agent first.

## 9. Try it in dry-run mode (needs the person)

Ask the person to run this in a terminal of their own and say **"Hey Zora, say hello. Do it, Zora."**:

```bash
/Applications/Zora.app/Contents/MacOS/zora run --dry-run
```

A notification should show the task text, but nothing runs. They stop it with Ctrl-C. If they'd rather skip this,
go on.

## 10. Start Zora at login

```bash
"$Z/zora" install
"$Z/zora" status
"$Z/zorad" status
```

`zora status` should show microphone `granted`, notifications `authorized`, login item `enabled`, the speech model
installed and config `ok`. If the login item says it requires approval, ask the person to turn Zora on in System
Settings → General → Login Items. A waveform icon then appears in the menu bar.

## 11. Optional: hands-free desktop helper (Claude Code)

Do this only if the person said yes to question 5. Afterwards they can say things like "Hey Zora, open Firefox and
get me to my Gmail. Do it, Zora", "pull up the latest docs from Notion and tell me what's in them" or "draft a Slack
message to Anna that I'm running late".

Zora runs one agent in one folder. Use a separate folder with no code in it, for example `~/zora-workspace`, and make it
Zora's project folder. If the person would rather keep their coding project as Zora's folder, put the instructions
below into that project's `AGENTS.md` instead and skip the `workspace` change.

**The folder and its instructions.** The `app` helper is the only way the agent opens apps, so it can't use `open` to
run a script or open a local file. The instructions are appended, so an `AGENTS.md` already in the folder keeps
its content:

```bash
D=~/zora-workspace
mkdir -p "$D/bin"
cat > "$D/bin/app" <<'EOF'
#!/bin/bash
# app <App name> [http(s) URL]: open or bring an app to the front, optionally at a web page.
# app --list: installed apps.
set -euo pipefail
if [[ ${1:-} == --list ]]; then
    for d in /Applications /System/Applications /System/Applications/Utilities "$HOME/Applications"; do
        [[ -d $d ]] && /bin/ls "$d"
    done | sed -n 's/\.app$//p' | sort -u
    exit 0
fi
name=${1:?usage: app <App name> [http(s) URL] | app --list}
url=${2:-}
if [[ $name == -* || $name == */* ]]; then echo "app: give an app name, not a path: $name" >&2; exit 2; fi
if [[ -n $url && ! $url =~ ^https?:// ]]; then echo "app: only http and https URLs: $url" >&2; exit 2; fi
exec /usr/bin/open -a "$name" ${url:+"$url"}
EOF
chmod +x "$D/bin/app"
cat >> "$D/AGENTS.md" <<EOF
# Zora desktop helper

Zora heard a spoken command and started you with it. Nobody watches this terminal: the person may be across the
room. Your final answer is all they get, so keep it to a few short sentences. When they ask for information, the
answer is the information itself.

- Open or switch to an app: \`$D/bin/app <App name> [https URL]\`. "Highlight Firefox" or "bring up Slack" mean
  \`bin/app <name>\`; "get me to my Gmail" means \`bin/app Firefox https://mail.google.com\`. \`bin/app --list\` lists
  installed apps. Don't use \`open\` or \`osascript\` directly.
- Notion: \`notion-search\` or \`notion-list-recent-pages\` to find pages, \`notion-fetch\` to read them. "The latest
  docs" means the most recently edited pages.
- Slack: find people and channels with \`slack_search_users\` and \`slack_search_channels\`. Write messages with
  \`slack_send_message_draft\`; the person sends the draft. Say who it is for and what it says.
- Speech-to-text garbles words: "dogs" next to Notion means docs, "fire fox" means Firefox.
EOF
```

**Which connectors exist.** Run `claude mcp list` from the folder. Notion and Slack connected through claude.ai show
as `claude.ai Notion` and `claude.ai Slack`, and their tools are named `mcp__claude_ai_Notion__…` and
`mcp__claude_ai_Slack__…`. A server added with `claude mcp add <name>` uses `mcp__<name>__…`. If one shows
`Needs authentication`, ask the person to connect it in Claude first, or leave it out.

**The allowlist.** Nobody is there to approve a prompt, so Claude refuses any tool that isn't listed. Leave the
sending tools (`slack_send_message`) off the list: drafts are safe to get wrong, a sent message to a misheard name is
not. Using `edit` from step 7, drop the lines for connectors the person doesn't have:

```bash
d="$D" edit '.harnesses.claude.allowedTools += [
  "Bash(" + strenv(d) + "/bin/app *)",
  "mcp__claude_ai_Notion__notion-search",
  "mcp__claude_ai_Notion__notion-fetch",
  "mcp__claude_ai_Notion__notion-list-recent-pages",
  "mcp__claude_ai_Slack__slack_search_users",
  "mcp__claude_ai_Slack__slack_search_channels",
  "mcp__claude_ai_Slack__slack_read_channel",
  "mcp__claude_ai_Slack__slack_send_message_draft"
] | .harnesses.claude.allowedTools |= unique'
```

`d` must be the full path (yq doesn't expand `~`), which `$D` already is.

**Make it Zora's folder**, unless the instructions went into the project's `AGENTS.md`. Use the workspace that
`"$Z/zorad" settings` prints as `workspace`:

```bash
"$Z/zorad" settings set "{\"workspace\": \"$D\", \"expect\": {\"harness\": \"claude\", \"workspace\": \"<current workspace>\"}}"
```

`problems` must be empty.

**Check it.** Run what Zora runs, from the folder. Firefox (or the person's browser) should come to the front at
example.com, and Claude should print a one-line answer:

```bash
cd "$D"
tools=(); while IFS= read -r t; do tools+=("$t"); done < <(yq '.harnesses.claude.allowedTools[]' ~/.config/zora/config.yaml)
claude -p "Open Firefox at example.com" --output-format text \
  --permission-mode "$(yq '.harnesses.claude.permissionMode // "default"' ~/.config/zora/config.yaml)" \
  --allowedTools "${tools[@]}" < /dev/null
```

If Notion is connected, try `"Tell me the titles of my three most recently edited Notion pages"` the same way.

## 12. Updating

For a new version, repeat steps 3 and 4, then restart the running copy (it starts again by itself):

```bash
launchctl kickstart -k gui/$(id -u)/dev.zora.agent
```

## 13. Tell the person

Summarize what you set up: the project folder, the agent, any changes to `permissionMode` or dictation apps,
and, if you did step 11, which apps and connectors the desktop helper may use.
Then remind them how to use it:

- Say **"Hey Zora"**, the task, then **"Do it, Zora"**. A notification shows the agent's answer.
- **"Never mind, Zora"** before "Do it" drops the task. **"Stop it, Zora"** stops a running one.
- The menu-bar icon has **Pause Listening** and **Settings…** (names, agent, project folder).

## If something goes wrong

| Symptom | Check |
|---|---|
| Menu bar shows a gear with a cross | `"$Z/zorad" status` lists the config problems. Zora starts listening by itself once they're fixed. |
| `<agent> not found on PATH` in a failed task | A new terminal can't find the agent either (`command -v <agent>`). Fix the shell's `PATH`, or add the folder to the `path` setting. |
| Codex tasks fail with a Git error | The project folder isn't in a Git repository. Use one, or add `--skip-git-repo-check` to `harnesses.codex.extraArgs`. |
| Microphone `denied` in `zora status` | System Settings → Privacy & Security → Microphone: turn Zora on. |
| No menu-bar icon | Check `~/Library/Logs/Zora/zora.log`, then run `"$Z/zora" install` again. |

## Uninstalling

```bash
"$Z/zora" uninstall
rm -rf /Applications/Zora.app
rm -rf ~/.config/zora "$HOME/Library/Application Support/Zora" ~/Library/Logs/Zora   # settings, transcript, logs
```

Ask before removing the settings and transcript.
