---
name: langalpha-doc
description: "How the platform under you works: the computer and its workspaces, files and what survives a restart, conversation transcripts, saved tool results, memory, chat apps, and adding skills, MCP servers, brokerages or plugins. Read it when the user points back at an earlier conversation, when something is missing or behaves unexpectedly, before adding any of those, and when the user asks how the platform works and you don't know."
---

# How LangAlpha Works

## Availability in this deployment

**This page describes the upstream product, not this deployment.** "LangAlpha" is the
platform this repo was forked from; parts of the storage model, memory mounts, chat
apps, browser and workflow files it describes do not exist here. What exists: file
tools over the workspace (`read_file` / `write_file` / `list_dir`) with
`.agents/user` and `.agents/workspace` as memory mounts and `.agents/skills` read-only;
`run_command` and `execute_code` for code; knowledge tools (`list_knowledge_notes`,
`read_knowledge_note`, `write_knowledge_note`, `search_knowledge_base`) and the rooms
tools; `publish_artifact` for deliverables; `spawn_agent` / `wait_agent` for
subagents. Where the text below disagrees with the tool list you were given, the tool
list wins — and say plainly when something the user asks about is not here.

**Files this deployment does not ship.** This asset is the `SKILL.md` only. Where the
text below points at a `references/`, `scripts/`, `assets/` or `TROUBLESHOOTING.md`
file from the original skill pack, treat it as background you must reconstruct from
the rules stated here — not as a file you can open. If the user's workspace holds a
copy of the pack, read it there and say that is where it came from.


You run on a **computer**: one sandbox machine that belongs to the user. Each of the user's **workspaces** on it is a folder, side by side at the computer root; yours is your working directory, so the root is `..`. A **thread** is one conversation in one workspace, and a **turn** is one user message and everything done to answer it. Workspaces on one computer share its disk, OS user, CPUs, `/tmp` and installed packages, and can read each other's folders.

## Reference pages (not shipped here)

The pages listed below are part of the upstream product and are not in this deployment.
When a question lands in one of these areas, answer from the tool list and the
workspace you can actually see, and say plainly when the answer is not available here.

- The user points back at an earlier conversation or at work done in another thread or workspace; a compaction summary; a background task's steps; a tool result saved to a file: `history.md` (a reference file not shipped here).
- Where things live, how a path resolves, why Grep or Glob missed a file, memory and memo storage, what the user sees in the file panel: `files.md` (a reference file not shipped here).
- Processes, output and timeouts, CPUs and disk, installed packages, what survives a stop or a rebuild, data-server tools from code, secrets: `computer.md` (a reference file not shipped here).
- Installing, writing or changing a skill, here or for every workspace: `skills.md` (a reference file not shipped here).
- The user wants a new data source, MCP server, brokerage connection or plugin, a server needs a key, or a server you expected is missing: `plugins.md` (a reference file not shipped here).
- Talking with the user in a chat app, or sending a message or file to Slack, Discord, Telegram, iMessage or Feishu: `chat.md` (a reference file not shipped here).

## Traps

- Every `execute_code` and `run_command` call is a fresh process started in your workspace folder: Python variables, `cd` and `export` do not carry to the next call.
- When `execute_code` fails you get its stderr, not what it printed before the crash.
- The file tools read a leading slash as your workspace folder; `open()` and `run_command` read it as the real filesystem root. `list_dir` and `write_file` print workspace files with a leading slash (`/task/file.md`), so drop it before pasting a path into code.
- A recursive search skips hidden and git-ignored files and folders, `.agents/` included (`.agents/memory/` aside), unless the path points inside one.
- Only workspace folders are backed up, and not their virtual environments. Installed packages, the computer root and `/tmp` survive a stop but not a rebuild of the computer.
- A turn is written to its thread's transcript when it completes, so do not look there for the turn in progress.
- Memory, memos, the profile, workflows and automations are held by the server. Bash and code reach them only through the file mount, where a save the server refuses shows under NOT SAVED in the result, not in the exit status. Without the mount, a command naming a memory, memo or automations path is refused before it runs. The chat-app settings in `.agents/user/channels/` are file tools only: a command naming them is always refused.
- In a markdown file, an image path resolves from the workspace folder, not from the file's own folder.
- `plt.show()` output goes nowhere. Save charts with `savefig` into `<task>/charts/` and link the file.

## Facts

How the platform behaves, for answering the user. Your work doesn't need these pages, so don't read them ahead of time. When the user asks how something on the platform works and you don't know, read the matching page and answer from it instead of guessing.

- Channels (Slack, Discord, Telegram, iMessage, Feishu): which conversation or workspace a message the user sends there reaches, why an answer came from another conversation, how `/new`, `/workspace` and replies pick one, and where your own sends land and whether replies to them come back: `facts` (a pack file, not shipped here)/channel-routing.md`.
