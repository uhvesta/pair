// @ts-check
// pair for VS Code: the editor adapter.
//
// The core (`pair core`) decides everything; this file only carries out what
// it asks (open a file, apply an edit, draw the agent cursor, show a
// narration, run a confirmed command) and reports what happens in the editor
// (edits with their origin, saves, the human's messages and decisions).
// Protocol: docs/protocol.md, `pair.editor/1`, NDJSON JSON-RPC over the
// core's stdio. Columns are UTF-16 code units, as VS Code counts them.
//
// Plain JavaScript with no dependencies: nothing to build.

"use strict";

const vscode = require("vscode");
const cp = require("child_process");
const fs = require("fs");
const path = require("path");
const readline = require("readline");
const os = require("os");

/** @typedef {{line: number, character: number}} Pos */
/** @typedef {{start: Pos, end: Pos}} WireRange */

/** @type {PairSession | undefined} */
let session;
/** @type {vscode.ExtensionContext} */
let ctx;

function realpath(/** @type {string} */ p) {
  try {
    return fs.realpathSync.native(p);
  } catch {
    return path.resolve(p);
  }
}

/** Where `pair setup` (or an agent's `pair mcp`) said the binary is. */
function rememberedBin() {
  const dir = process.env.PAIR_STATE_DIR || path.join(os.homedir(), ".ai-pair");
  try {
    const p = fs.readFileSync(path.join(dir, "bin"), "utf8").trim();
    fs.accessSync(p, fs.constants.X_OK);
    return p;
  } catch {
    return "";
  }
}

function toRange(/** @type {WireRange} */ r) {
  return new vscode.Range(r.start.line, r.start.character, r.end.line, r.end.character);
}

function fromRange(/** @type {vscode.Range} */ r) {
  return { start: { line: r.start.line, character: r.start.character }, end: { line: r.end.line, character: r.end.character } };
}

function isFile(/** @type {vscode.TextDocument} */ d) {
  return d.uri.scheme === "file" && !d.isClosed;
}

class PairSession {
  constructor(/** @type {string} */ root) {
    this.root = root;
    /** @type {cp.ChildProcessWithoutNullStreams | undefined} */
    this.proc = undefined;
    this.nextId = 1;
    /** @type {Map<number, (ok: boolean, r: any) => void>} */
    this.pending = new Map();
    /** Origin of the change we are making right now. @type {string | null} */
    this.applying = null;
    /** @type {Set<string>} */
    this.saving = new Set();
    /** @type {Promise<void>} */
    this.queue = Promise.resolve();
    /** @type {any} */
    this.cursor = null;
    /** @type {Record<string, any>} */
    this.highlights = {};
    /** @type {{text: string, kind: string}[]} */
    this.narrations = [];
    /** @type {any} */
    this.status = null;
    /** @type {Record<string, any>} */
    this.commands = {};
    /** @type {any[]} */
    this.externals = [];
    this.terminalText = "";
    /** @type {vscode.Disposable[]} */
    this.disposables = [];
    this.out = vscode.window.createOutputChannel("pair");
    this.statusItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 100);
    this.statusItem.command = "pair.showLog";
    this.statusItem.text = "$(person) pair";
    this.statusItem.show();
    this.deco = {
      cursor: vscode.window.createTextEditorDecorationType({
        before: { contentText: "▌", color: new vscode.ThemeColor("pair.cursor"), margin: "0 -0.1ch 0 0" },
      }),
      cursorLabel: vscode.window.createTextEditorDecorationType({
        after: { color: new vscode.ThemeColor("pair.cursor"), fontStyle: "italic", margin: "0 0 0 1ch" },
      }),
      select: vscode.window.createTextEditorDecorationType({ backgroundColor: new vscode.ThemeColor("pair.selection") }),
      point: vscode.window.createTextEditorDecorationType({
        backgroundColor: new vscode.ThemeColor("pair.point"),
        border: "1px solid",
        borderColor: new vscode.ThemeColor("pair.cursor"),
      }),
      external: vscode.window.createTextEditorDecorationType({
        backgroundColor: new vscode.ThemeColor("pair.external"),
        isWholeLine: true,
      }),
    };
    /** @type {vscode.Terminal | undefined} */
    this.terminal = undefined;
    /** @type {vscode.EventEmitter<string> | undefined} */
    this.termWrite = undefined;
  }

  // MARK: wire

  send(/** @type {any} */ msg) {
    if (!this.proc) return;
    msg.jsonrpc = "2.0";
    this.proc.stdin.write(JSON.stringify(msg) + "\n");
  }

  notify(/** @type {string} */ method, /** @type {any} */ params) {
    this.send({ method, params });
  }

  request(/** @type {string} */ method, /** @type {any} */ params) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, (ok, r) => (ok ? resolve(r) : reject(new Error(r))));
      this.send({ id, method, params });
    });
  }

  start() {
    const cfg = vscode.workspace.getConfiguration("pair");
    const bin = cfg.get("bin") || process.env.PAIR_BIN || rememberedBin() || "pair";
    const proc = cp.spawn(String(bin), ["core", "--root", this.root], { cwd: this.root, stdio: ["pipe", "pipe", "pipe"], env: process.env });
    this.proc = proc;
    proc.on("error", (e) => {
      vscode.window.showErrorMessage(`pair: couldn't start \`${bin} core\`: ${e.message}`);
      this.proc = undefined;
    });
    proc.on("exit", (code) => {
      this.proc = undefined;
      this.clearDecorations();
      this.statusItem.text = "$(person) pair (stopped)";
      if (code) this.out.appendLine(`pair core exited (${code})`);
    });
    proc.stderr.on("data", (d) => this.out.append(String(d)));
    readline.createInterface({ input: proc.stdout }).on("line", (line) => {
      if (!line.trim()) return;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        return;
      }
      // One at a time, in order: a reply never overtakes the notifications before it.
      this.queue = this.queue.then(() => this.onMessage(msg)).catch((e) => this.out.appendLine(`pair: ${e?.stack || e}`));
    });

    this.disposables.push(
      vscode.workspace.onDidChangeTextDocument((e) => this.onChange(e)),
      vscode.workspace.onDidOpenTextDocument((d) => {
        if (isFile(d)) this.notify("buffer_opened", this.docInfo(d));
      }),
      vscode.workspace.onDidCloseTextDocument((d) => {
        if (isFile(d)) this.notify("buffer_closed", { path: realpath(d.uri.fsPath) });
      }),
      vscode.workspace.onDidSaveTextDocument((d) => {
        const p = realpath(d.uri.fsPath);
        if (isFile(d) && !this.saving.has(p)) this.notify("buffer_saved", { path: p, text: d.getText() });
      }),
      vscode.window.onDidChangeVisibleTextEditors(() => this.redraw()),
    );

    let settings = {
      confirm_commands: cfg.get("confirmCommands"),
      autosave: cfg.get("autosave"),
      watch: cfg.get("watch"),
      speed: cfg.get("speed"),
    };
    const wpm = cfg.get("typingSpeed");
    if (typeof wpm === "number" && wpm > 0) settings.wpm = wpm;
    if (process.env.PAIR_SETTINGS) {
      try {
        settings = { ...settings, ...JSON.parse(process.env.PAIR_SETTINGS) };
      } catch {}
    }
    const buffers = vscode.workspace.textDocuments.filter(isFile).map((d) => this.docInfo(d));
    this.request("initialize", {
      protocol: "pair.editor/1",
      editor: "vscode",
      root: this.root,
      position_encoding: "utf-16",
      buffers,
      settings,
    }).catch((e) => vscode.window.showErrorMessage(`pair: ${e.message}`));
  }

  stop() {
    this.proc?.kill();
    this.proc = undefined;
    this.clearDecorations();
    for (const d of this.disposables) d.dispose();
    for (const d of Object.values(this.deco)) d.dispose();
    this.statusItem.dispose();
    this.terminal?.dispose();
    this.out.dispose();
  }

  // MARK: documents

  docInfo(/** @type {vscode.TextDocument} */ d) {
    return { path: realpath(d.uri.fsPath), text: d.getText(), dirty: d.isDirty, version: d.version };
  }

  abs(/** @type {string} */ p) {
    return path.isAbsolute(p) ? p : path.join(this.root, p);
  }

  findDoc(/** @type {string} */ p) {
    return vscode.workspace.textDocuments.find((d) => isFile(d) && realpath(d.uri.fsPath) === p);
  }

  onChange(/** @type {vscode.TextDocumentChangeEvent} */ e) {
    const d = e.document;
    if (!isFile(d) || e.contentChanges.length === 0) return;
    // Ours, or VS Code reloading a clean file from disk, or the human.
    const origin = this.applying ?? (!d.isDirty && e.reason === undefined ? "disk" : "user");
    this.notify("buffer_changed", {
      path: realpath(d.uri.fsPath),
      version: d.version,
      origin,
      dirty: d.isDirty,
      changes: e.contentChanges.map((c) => ({ range: fromRange(c.range), text: c.text })),
    });
    this.redraw();
  }

  async show(/** @type {vscode.TextDocument} */ doc) {
    const visible = vscode.window.visibleTextEditors.find((e) => e.document === doc);
    if (visible && vscode.window.activeTextEditor === visible) return visible;
    return vscode.window.showTextDocument(doc, { preview: false, preserveFocus: false, viewColumn: visible?.viewColumn });
  }

  async withOrigin(/** @type {string | null} */ origin, /** @type {() => Thenable<any>} */ f) {
    const before = this.applying;
    this.applying = origin;
    try {
      return await f();
    } finally {
      this.applying = before;
    }
  }

  async openFile(/** @type {string} */ p, /** @type {boolean} */ reload) {
    const doc = this.findDoc(p) ?? (await vscode.workspace.openTextDocument(vscode.Uri.file(p)));
    const editor = await this.show(doc);
    if (reload) {
      const disk = fs.readFileSync(p, "utf8");
      if (doc.getText() !== disk || doc.isDirty) {
        await this.withOrigin("disk", () => vscode.commands.executeCommand("workbench.action.files.revert"));
      }
    }
    return { ...this.docInfo(editor.document) };
  }

  async save(/** @type {vscode.TextDocument} */ doc) {
    const p = realpath(doc.uri.fsPath);
    this.saving.add(p);
    try {
      if (!(await doc.save())) throw new Error(`couldn't save ${p}`);
    } finally {
      this.saving.delete(p);
    }
    this.notify("buffer_saved", { path: p, text: doc.getText() });
  }

  // MARK: rendering

  clearDecorations() {
    for (const e of vscode.window.visibleTextEditors) {
      for (const d of Object.values(this.deco)) e.setDecorations(d, []);
    }
  }

  redraw() {
    for (const e of vscode.window.visibleTextEditors) {
      const p = realpath(e.document.uri.fsPath);
      const c = this.cursor && this.cursor.path === p ? this.cursor : null;
      if (c) {
        const pos = e.document.validatePosition(new vscode.Position(c.pos.line, c.pos.character));
        e.setDecorations(this.deco.cursor, [new vscode.Range(pos, pos)]);
        e.setDecorations(this.deco.cursorLabel, [
          { range: new vscode.Range(pos, pos), renderOptions: { after: { contentText: c.label || "pair" } } },
        ]);
      } else {
        e.setDecorations(this.deco.cursor, []);
        e.setDecorations(this.deco.cursorLabel, []);
      }
      /** @type {Record<string, vscode.DecorationOptions[]>} */
      const byKind = { select: [], point: [], external: [] };
      for (const h of Object.values(this.highlights)) {
        if (h.path !== p) continue;
        const list = byKind[h.kind] ?? byKind.select;
        list.push({
          range: e.document.validateRange(toRange(h.range)),
          hoverMessage: h.label || undefined,
          renderOptions: h.label ? { after: { contentText: ` ${h.label}`, fontStyle: "italic" } } : undefined,
        });
      }
      e.setDecorations(this.deco.select, byKind.select);
      e.setDecorations(this.deco.point, byKind.point);
      e.setDecorations(this.deco.external, byKind.external);
    }
  }

  narrate(/** @type {string} */ text, /** @type {string} */ kind) {
    this.narrations.push({ text, kind });
    const prefix = { say: "pair: ", system: "· ", summary: "✓ " }[kind] ?? "";
    this.out.appendLine(prefix + text);
    if (kind === "say") vscode.window.setStatusBarMessage(`$(comment) ${text}`, Math.max(2500, text.length * 60));
    if (kind === "summary") vscode.window.showInformationMessage(`pair: ${text}`);
  }

  // MARK: commands and outside changes

  term() {
    if (!this.terminal || this.terminal.exitStatus) {
      const write = new vscode.EventEmitter();
      this.termWrite = write;
      this.terminal = vscode.window.createTerminal({
        name: "pair",
        pty: { onDidWrite: write.event, open: () => {}, close: () => {} },
      });
    }
    this.terminal.show(true);
    return this.termWrite;
  }

  termOut(/** @type {string} */ s) {
    this.terminalText += s;
    this.term()?.fire(s.replace(/\r?\n/g, "\r\n"));
  }

  decide(/** @type {string} */ id, /** @type {string} */ decision) {
    if (this.commands[id]) this.commands[id].state = "decided";
    this.notify("command_decision", { request_id: id, decision });
  }

  async askCommand(/** @type {any} */ p) {
    const choices = ["Run", "Allow for session"];
    const values = ["run", "allow_session"];
    if (p.can_allow) {
      choices.push("Allow always");
      values.push("allow_always");
    }
    choices.push("Skip");
    values.push("skip");
    const detail = p.can_allow ? ` ("Allow always" remembers \`${p.rule}\` for this project)` : "";
    const pick = await vscode.window.showWarningMessage(`pair wants to run: ${p.command}${detail}`, ...choices);
    if (this.commands[p.request_id]?.state !== "requested") return; // decided elsewhere
    this.decide(p.request_id, pick ? values[choices.indexOf(pick)] : "skip");
  }

  runCommand(/** @type {any} */ p) {
    const c = this.commands[p.request_id] ?? { ...p };
    c.state = "running";
    this.commands[p.request_id] = c;
    this.termOut(`$ ${p.command}\n`);
    let output = "";
    const child = cp.spawn("sh", ["-c", p.command], { cwd: p.cwd || this.root, env: process.env });
    const take = (/** @type {Buffer} */ d) => {
      output += String(d);
      this.termOut(String(d));
    };
    child.stdout.on("data", take);
    child.stderr.on("data", take);
    child.on("error", (e) => {
      c.state = "done";
      this.notify("command_output", { request_id: p.request_id, exit_code: null, output: `couldn't start: ${e.message}` });
    });
    child.on("close", (code) => {
      c.state = "done";
      c.exit_code = code;
      this.notify("command_output", { request_id: p.request_id, exit_code: code, output });
    });
  }

  async askExternal(/** @type {any} */ p) {
    const rel = path.relative(this.root, p.path);
    const pick = await vscode.window.showInformationMessage(
      `${rel} changed outside pair (${p.attribution}): +${p.added} −${p.removed}`,
      "Keep",
      "Revert",
      "Show instantly",
    );
    if (!pick) return;
    this.notify("external_decision", { id: p.id, decision: { Keep: "keep", Revert: "revert", "Show instantly": "show_instantly" }[pick] });
  }

  // MARK: dispatch

  async onMessage(/** @type {any} */ msg) {
    if (msg.method === undefined) {
      const cb = this.pending.get(msg.id);
      this.pending.delete(msg.id);
      cb?.(!msg.error, msg.error ? msg.error.message : msg.result);
      return;
    }
    const p = msg.params ?? {};
    if (msg.id === undefined || msg.id === null) {
      this.onNotification(msg.method, p);
      return;
    }
    try {
      const result = await this.onRequest(msg.method, p);
      this.send({ id: msg.id, result: result ?? {} });
    } catch (e) {
      this.send({ id: msg.id, error: { code: -32000, message: String(/** @type {any} */ (e)?.message ?? e) } });
    }
  }

  async onRequest(/** @type {string} */ method, /** @type {any} */ p) {
    switch (method) {
      case "open_file":
        return this.openFile(this.abs(p.path), !!p.reload);
      case "apply_edit": {
        const file = this.abs(p.path);
        const doc = this.findDoc(file) ?? (await vscode.workspace.openTextDocument(vscode.Uri.file(file)));
        const editor = await this.show(doc);
        const ok = await this.withOrigin("agent", () =>
          editor.edit((b) => b.replace(doc.validateRange(toRange(p.range)), p.text), {
            undoStopBefore: p.undo !== "join",
            undoStopAfter: !!p.last,
          }),
        );
        if (!ok) throw new Error("the edit was rejected");
        return { version: doc.version };
      }
      case "save_files":
        for (const f of p.paths ?? [p.path]) {
          const doc = this.findDoc(this.abs(f));
          if (doc?.isDirty) await this.save(doc);
        }
        return {};
      case "test.get_state":
        return this.state();
      case "test.user_edit": {
        const file = this.abs(p.path);
        const doc = this.findDoc(file) ?? (await vscode.workspace.openTextDocument(vscode.Uri.file(file)));
        const editor = await this.show(doc);
        const end = doc.lineAt(doc.lineCount - 1).range.end;
        const range = p.range ? doc.validateRange(toRange(p.range)) : new vscode.Range(end, end);
        await this.withOrigin(null, () => editor.edit((b) => b.replace(range, p.text)));
        return { text: doc.getText() };
      }
      case "test.user_action":
        return this.userAction(p);
      case "test.quit":
        // After the reply is out.
        setTimeout(() => vscode.commands.executeCommand("workbench.action.quit"), 50);
        return {};
      case "test.undo": {
        const doc = this.findDoc(this.abs(p.path));
        if (!doc) throw new Error("file not open");
        // `undo` acts on the editor with keyboard focus, and a new window may
        // not have it yet: focus the editor, and try again until the
        // document actually changes (bounded: the window is settling).
        const before = doc.version;
        for (let i = 0; i < 50 && doc.version === before; i++) {
          await this.show(doc);
          await vscode.commands.executeCommand("workbench.action.focusActiveEditorGroup");
          await this.withOrigin(null, () => vscode.commands.executeCommand("undo"));
          if (doc.version === before) await new Promise((r) => setTimeout(r, 100));
        }
        if (doc.version === before) throw new Error("undo had no effect (editor never took focus)");
        return { text: doc.getText() };
      }
      default:
        if (method.startsWith("test.")) throw new Error(`unknown test hook ${method}`);
        this.onNotification(method, p);
        return {};
    }
  }

  onNotification(/** @type {string} */ method, /** @type {any} */ p) {
    switch (method) {
      case "render_cursor":
        this.cursor = p.path ? { path: p.path, pos: p.pos, label: p.label } : null;
        this.redraw();
        if (this.cursor) {
          const e = vscode.window.visibleTextEditors.find((e) => realpath(e.document.uri.fsPath) === p.path);
          if (e) e.revealRange(new vscode.Range(p.pos.line, 0, p.pos.line, 0), vscode.TextEditorRevealType.InCenterIfOutsideViewport);
        }
        break;
      case "render_highlight":
        if (p.range) this.highlights[p.id] = p;
        else delete this.highlights[p.id];
        this.redraw();
        break;
      case "narrate":
        this.narrate(p.text, p.kind);
        break;
      case "set_status":
        this.status = p;
        this.statusItem.text = p.session
          ? `$(person) pair: ${p.state}${p.turn === "user" ? " (your turn)" : ""} · ${p.wpm} WPM`
          : "$(person) pair";
        break;
      case "request_command":
        this.commands[p.request_id] = { ...p, state: "requested" };
        this.askCommand(p);
        break;
      case "command_cancelled":
        if (this.commands[p.request_id]) this.commands[p.request_id].state = "cancelled";
        break;
      case "run_command":
        this.runCommand(p);
        break;
      case "show_external":
        this.externals.push({ ...p, kind: "show" });
        this.askExternal(p);
        break;
      default:
        if (method.startsWith("external_")) {
          this.externals.push({ ...p, kind: method.slice("external_".length) });
          if (method === "external_summary") this.narrate(`${p.count} files changed outside pair (${p.reason})`, "system");
          if (method === "external_conflict")
            vscode.window.showWarningMessage(`${path.relative(this.root, p.path)} changed on disk but has unsaved edits here.`);
        }
    }
  }

  // MARK: test hooks

  state() {
    /** @type {Record<string, any>} */
    const buffers = {};
    for (const d of vscode.workspace.textDocuments.filter(isFile)) {
      buffers[realpath(d.uri.fsPath)] = { text: d.getText(), dirty: d.isDirty };
    }
    return {
      editor: "vscode",
      buffers,
      cursor: this.cursor ? { path: this.cursor.path, pos: this.cursor.pos } : null,
      highlights: this.highlights,
      narrations: this.narrations,
      status: this.status,
      commands: this.commands,
      externals: this.externals,
      terminal: this.terminalText,
    };
  }

  async userAction(/** @type {any} */ p) {
    switch (p.action) {
      case "message":
        this.notify("user_message", { text: p.text });
        break;
      case "interrupt":
      case "pause":
      case "resume":
        this.notify(p.action, {});
        break;
      case "turn":
        this.notify("turn_change", { turn: p.turn });
        break;
      case "decide": {
        const id = p.request_id ?? Object.keys(this.commands).reverse().find((k) => this.commands[k].state === "requested");
        if (!id) throw new Error("no command is waiting for a decision");
        this.decide(id, p.decision);
        break;
      }
      case "external": {
        const id = p.id ?? [...this.externals].reverse().find((e) => e.kind === "show")?.id;
        if (id === undefined) throw new Error("no outside change is showing");
        this.notify("external_decision", { id, decision: p.decision });
        break;
      }
      case "save": {
        const doc = this.findDoc(this.abs(p.path));
        if (doc) await this.save(doc);
        break;
      }
      case "open":
        await this.openFile(this.abs(p.path), false);
        break;
      case "viewport":
        this.notify("viewport_away", { away: !!p.away });
        break;
      case "speed":
        this.notify("set_speed", { wpm: p.wpm ?? null });
        break;
      default:
        throw new Error(`unknown user action ${p.action}`);
    }
    return {};
  }
}

/** `pair: Set typing speed…`: presets, a custom number, or the default. Saved as `pair.typingSpeed`. */
async function pickSpeed() {
  const cfg = vscode.workspace.getConfiguration("pair");
  const now = cfg.get("typingSpeed");
  const presets = [50, 100, 150, 200, 300];
  const items = [
    ...presets.map((w) => ({ label: `${w} WPM`, wpm: w, description: w === now ? "current" : "" })),
    { label: "Custom…", wpm: -1, description: "" },
    { label: "Default", wpm: 0, description: "let the agent choose (about 270 WPM)" },
  ];
  const pick = await vscode.window.showQuickPick(items, { title: "pair: typing speed (words a minute)" });
  if (!pick) return;
  let wpm = pick.wpm;
  if (wpm < 0) {
    const v = await vscode.window.showInputBox({
      title: "pair: typing speed",
      prompt: "Words a minute",
      value: typeof now === "number" && now > 0 ? String(now) : "120",
      validateInput: (s) => (Number(s) > 0 ? undefined : "A number above 0"),
    });
    if (!v) return;
    wpm = Number(v);
  }
  // The configuration listener tells the running core.
  await cfg.update("typingSpeed", wpm, vscode.ConfigurationTarget.Global);
}

function start() {
  if (session?.proc) return;
  const folder = vscode.workspace.workspaceFolders?.[0];
  if (!folder || folder.uri.scheme !== "file") {
    vscode.window.showWarningMessage("pair: open a folder first.");
    return;
  }
  session?.stop();
  session = new PairSession(realpath(folder.uri.fsPath));
  session.start();
}

/** @param {vscode.ExtensionContext} context */
function activate(context) {
  ctx = context;
  const reg = (/** @type {string} */ id, /** @type {(...a: any[]) => any} */ f) =>
    context.subscriptions.push(vscode.commands.registerCommand(id, f));
  reg("pair.start", start);
  reg("pair.stop", () => {
    session?.stop();
    session = undefined;
  });
  reg("pair.say", async () => {
    const text = await vscode.window.showInputBox({ prompt: "Tell the agent", placeHolder: "use a BTreeMap instead" });
    if (text) session?.notify("user_message", { text });
  });
  reg("pair.interrupt", () => session?.notify("interrupt", {}));
  reg("pair.pause", () => session?.notify("pause", {}));
  reg("pair.resume", () => session?.notify("resume", {}));
  reg("pair.takeTurn", () => session?.notify("turn_change", { turn: "user" }));
  reg("pair.handBack", () => session?.notify("turn_change", { turn: "agent" }));
  reg("pair.showLog", () => session?.out.show(true));
  reg("pair.setSpeed", pickSpeed);
  context.subscriptions.push(
    vscode.workspace.onDidChangeConfiguration((e) => {
      if (!e.affectsConfiguration("pair.typingSpeed")) return;
      const wpm = vscode.workspace.getConfiguration("pair").get("typingSpeed");
      session?.notify("set_speed", { wpm: typeof wpm === "number" && wpm > 0 ? wpm : null });
    }),
  );
  context.subscriptions.push({ dispose: () => session?.stop() });
  const auto = process.env.PAIR_AUTOSTART === "1" || vscode.workspace.getConfiguration("pair").get("autostart");
  if (auto && vscode.workspace.workspaceFolders?.length) start();
}

function deactivate() {
  session?.stop();
  session = undefined;
}

module.exports = { activate, deactivate };
