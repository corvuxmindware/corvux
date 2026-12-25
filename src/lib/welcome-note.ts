/** The starter note Corvux puts in a new roost.
 *
 *  ONE copy, used by both writers: the onboarding checkbox
 *  (`Onboarding.tsx`) and the empty-roost auto-seed (`stores/roost.ts`).
 *  They used to carry two different texts, and both drifted (a Gemini-only
 *  key hint, "semantic" search after embeddings were removed, no word about
 *  tasks or reminders).
 *
 *  It is the only in-app guide most people read, so it must teach the core
 *  loop: notes, links, tasks with dates, reminders, the agent, and
 *  connecting an outside AI app. Keep it short; a long welcome note gets
 *  deleted unread. `tests/unit/welcome-note.test.ts` checks that every
 *  shortcut and phone control named here is a real one and that the
 *  examples create no live tasks, tags or links.
 *
 *  One text for every platform, on purpose. The note syncs, so a note made
 *  on a computer is read on a phone and the other way round. It names the
 *  computer shortcut and the phone tap side by side.
 *
 *  Examples sit inside code on purpose: the indexer skips fenced blocks and
 *  inline code, so the sample tasks never become real tasks or fire a
 *  reminder, and the sample tag never lands in the user's tag list. */

/** Title, and the filename without `.md`. */
export const WELCOME_NOTE_TITLE = "Welcome to Corvux";

export const WELCOME_NOTE = `# Welcome to Corvux

This is a real note in your roost (your notes folder). Edit it, delete it, or link to it. Everything you write is saved as plain Markdown files on your device.

## The basics

- **Link notes:** type \`[[\` and pick a note. That note then lists this one under its backlinks.
- **Tag notes:** type \`#\` and a word, like \`#idea\`.

**On a computer:** \`Ctrl+N\` makes a new note and \`Ctrl+D\` opens today's daily note. \`Ctrl+O\` jumps to a note by name, and \`Ctrl+Shift+F\` searches inside every note. On a Mac, use \`Cmd\` instead of \`Ctrl\`. Press \`Ctrl+/\` to see every shortcut.

**On a phone or tablet:** tap **+** at the bottom for a new note. Tap the button at the top left to open the side panel. There, **Files** has a button for today's daily note and **Settings** at the bottom, and **Search** searches inside every note.

## Tasks and reminders

The easy way: open the Tasks panel. On a computer, press \`Ctrl+T\`. On a phone, open **More → Tasks** in the side panel and tap **Add task**. Type the task and pick a date. Pick a time as well and Corvux sends you a reminder.

You can also type tasks straight into any note. A checkbox becomes a task once it has a date. Add a time and it becomes a reminder:

\`\`\`
- [ ] Pay the electricity bill 📅 2027-01-05
- [ ] Call the dentist 📅 2027-01-05 ⏰ 16:30
\`\`\`

In a daily note, every checkbox counts as a task, even \`- [ ] Buy milk\` with no date of its own. It has no due date, though, so it shows under **No date**, is never overdue and sends no reminder. Add a \`📅\` date to give it one.

## Ask your notes (Corvux Agent)

On a computer, press \`Ctrl+L\`. On a phone, tap the Corvux button next to **+**. Then ask, for example, "What did I promise to do this week?" Each answer shows the notes it used. Before the agent changes or creates a note, it shows you the change and waits for your OK. Add an AI key first in **Settings → AI Models**.

## Use Corvux from your own AI app

Claude Desktop, Cursor, Claude Code and Codex can search your notes and add tasks for you. Set this up on your computer in **Settings → Connect AI tools**. It starts as read-only. Choose a higher access level there if you want the AI app to save notes and tasks. Using Claude Code, Codex or Cursor? Also press **Install** under **Corvux skill** there, so they use Corvux's tools instead of opening your note files.

## Good to know

- AI is opt-in. When you chat, your question and the note snippets the agent found go to the AI provider you chose. **Settings → Privacy** shows exactly what leaves your device.
- Deleted notes go to \`.corvux-trash/\` inside your roost folder. You can restore them from your file manager.
- On a computer, \`Ctrl+P\` opens the command palette.

**Try it now:** make a note about something you're working on and link it back here with \`[[Welcome to Corvux]]\`.
`;
