'use strict';

const childProcess = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');
const vscode = require('vscode');

function executable() {
  const configured = vscode.workspace.getConfiguration('mo').get('executablePath', 'mo');
  if (configured && configured !== 'mo') {
    return configured;
  }
  const local = path.join(os.homedir(), '.local', 'bin', 'mo');
  try {
    fs.accessSync(local, fs.constants.X_OK);
    return local;
  } catch (_) {
    return 'mo';
  }
}

const range = ({ start, end }) =>
  new vscode.Range(start.line, start.character, end.line, end.character);

const coordinates = (value) => ({ line: value.line, character: value.character });

const location = (item) => new vscode.Location(vscode.Uri.parse(item.uri), range(item.range));

function edits(changes) {
  const result = new vscode.WorkspaceEdit();
  for (const [uri, items] of Object.entries(changes)) {
    result.set(vscode.Uri.parse(uri), items.map((item) =>
      vscode.TextEdit.replace(range(item.range), item.newText)));
  }
  return result;
}

function activate(context) {
  const diagnostics = vscode.languages.createDiagnosticCollection('mo');
  const log = vscode.window.createOutputChannel('Mo Language Server');
  const root = vscode.workspace.workspaceFolders?.[0]?.uri;
  const child = childProcess.spawn(executable(), ['lsp'], {
    cwd: root?.scheme === 'file' ? root.fsPath : undefined,
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  const pending = new Map();
  let stopped = false;
  let id = 0;
  let buffer = Buffer.alloc(0);
  let length = null;
  const maxMessage = 16 * 1024 * 1024;

  function stop() {
    if (stopped) return;
    stopped = true;
    child.kill();
    for (const finish of pending.values()) finish(undefined);
    diagnostics.clear();
  }

  function send(message) {
    if (stopped) return;
    const body = Buffer.from(JSON.stringify({ jsonrpc: '2.0', ...message }));
    child.stdin.write(Buffer.concat([
      Buffer.from('Content-Length: ' + body.length + '\r\n\r\n'),
      body,
    ]));
  }

  function request(method, params, token) {
    if (stopped || token?.isCancellationRequested) return Promise.resolve(undefined);
    return new Promise((resolve) => {
      const requestId = ++id;
      let cancellation;
      const finish = (value) => {
        clearTimeout(timer);
        cancellation?.dispose();
        pending.delete(requestId);
        resolve(value);
      };
      const timer = setTimeout(() => finish(undefined), 10000);
      pending.set(requestId, finish);
      cancellation = token?.onCancellationRequested(() => finish(undefined));
      send({ id: requestId, method, params });
    });
  }

  function receive(message) {
    if (message.id !== undefined) {
      pending.get(message.id)?.(message.result);
    }
    if (message.method === 'textDocument/publishDiagnostics') {
      const { uri, diagnostics: items } = message.params;
      diagnostics.set(vscode.Uri.parse(uri), items.map((item) => {
        const diagnostic = new vscode.Diagnostic(range(item.range), item.message, item.severity - 1);
        diagnostic.code = item.code;
        diagnostic.source = 'mo';
        return diagnostic;
      }));
    }
  }

  child.on('error', (error) => {
    log.appendLine(error.message);
    stop();
  });
  child.stdin.on('error', stop);
  child.on('close', stop);
  child.stderr.on('data', (chunk) => log.append(chunk.toString('utf8')));
  child.stdout.on('data', (chunk) => {
    if (stopped) return;
    buffer = Buffer.concat([buffer, chunk]);
    try {
      while (buffer.length) {
        if (length === null) {
          const header = buffer.indexOf('\r\n\r\n');
          if (header < 0) {
            if (buffer.length > 8192) stop();
            return;
          }
          const match = /^Content-Length:\s*(\d+)$/im.exec(buffer.subarray(0, header).toString('ascii'));
          length = match ? Number(match[1]) : 0;
          if (!length || length > maxMessage) {
            stop();
            return;
          }
          buffer = buffer.subarray(header + 4);
        }
        if (buffer.length < length) return;
        receive(JSON.parse(buffer.subarray(0, length).toString('utf8')));
        buffer = buffer.subarray(length);
        length = null;
      }
    } catch (error) {
      log.appendLine(error.message);
      stop();
    }
  });

  const ready = request('initialize', { processId: process.pid, rootUri: root?.toString(), capabilities: {} })
    .then((result) => {
      if (result) send({ method: 'initialized', params: {} });
      return Boolean(result);
    });
  const selector = { language: 'mo', scheme: 'file' };
  const document = (doc) => ({ uri: doc.uri.toString() });
  const position = (doc, at) => ({
    textDocument: document(doc), position: coordinates(at),
  });
  const notify = async (doc, method, params) => {
    if (doc.languageId === 'mo' && doc.uri.scheme === 'file' && await ready) {
      send({ method: 'textDocument/' + method, params });
    }
  };
  const open = (doc) => notify(doc, 'didOpen', {
    textDocument: { ...document(doc), version: doc.version, languageId: 'mo', text: doc.getText() },
  });
  const query = async (method, params, token) =>
    await ready ? request(method, params, token) : undefined;
  const point = (method, convert) => async (doc, at, token) => {
    const result = await query('textDocument/' + method, position(doc, at), token);
    return result == null ? undefined : convert(result);
  };
  const langs = vscode.languages;
  context.subscriptions.push(
    diagnostics, log, { dispose: stop },
    vscode.workspace.onDidOpenTextDocument(open),
    vscode.workspace.onDidChangeTextDocument(({ document: doc }) => notify(doc, 'didChange', {
      textDocument: { ...document(doc), version: doc.version },
      contentChanges: [{ text: doc.getText() }],
    })),
    vscode.workspace.onDidSaveTextDocument((doc) => notify(doc, 'didSave', { textDocument: document(doc) })),
    vscode.workspace.onDidCloseTextDocument((doc) => notify(doc, 'didClose', { textDocument: document(doc) })),
    langs.registerHoverProvider(selector, {
      provideHover: point('hover', (item) =>
        new vscode.Hover(new vscode.MarkdownString(item.contents.value), range(item.range))),
    }),
    langs.registerDefinitionProvider(selector, { provideDefinition: point('definition', location) }),
    langs.registerReferenceProvider(selector, {
      provideReferences: (doc, at, _context, token) => point('references', (items) => items.map(location))(doc, at, token),
    }),
    langs.registerCompletionItemProvider(selector, {
      provideCompletionItems: point('completion', (items) => items.map((item) =>
        new vscode.CompletionItem(item.label, item.kind - 1))),
    }, '.', ':'),
    langs.registerSignatureHelpProvider(selector, {
      provideSignatureHelp: point('signatureHelp', (item) => item),
    }, '(', ','),
    langs.registerDocumentSymbolProvider(selector, {
      async provideDocumentSymbols(doc, token) {
        const items = await query('textDocument/documentSymbol', { textDocument: document(doc) }, token);
        return items?.map((item) => new vscode.DocumentSymbol(item.name, '', item.kind - 1,
          range(item.range), range(item.selectionRange)));
      },
    }),
    langs.registerWorkspaceSymbolProvider({
      async provideWorkspaceSymbols(queryText, token) {
        const items = await query('workspace/symbol', { query: queryText }, token);
        return items?.map((item) => new vscode.SymbolInformation(item.name, item.kind - 1, '', location(item.location)));
      },
    }),
    langs.registerRenameProvider(selector, {
      prepareRename: point('prepareRename', range),
      async provideRenameEdits(doc, at, newName, token) {
        const change = await query('textDocument/rename', { ...position(doc, at), newName }, token);
        return change ? edits(change.changes) : undefined;
      },
    }),
    langs.registerCodeActionsProvider(selector, {
      async provideCodeActions(doc, target, _context, token) {
        const items = await query('textDocument/codeAction', {
          textDocument: document(doc), range: { start: coordinates(target.start), end: coordinates(target.end) },
        }, token);
        return items?.map((item) => {
          const action = new vscode.CodeAction(item.title, vscode.CodeActionKind.QuickFix);
          action.edit = edits(item.edit.changes);
          return action;
        });
      },
    }),
    langs.registerDocumentFormattingEditProvider(selector, {
      async provideDocumentFormattingEdits(doc, options, token) {
        const items = await query('textDocument/formatting', { textDocument: document(doc), options }, token);
        return items?.map((item) => vscode.TextEdit.replace(range(item.range), item.newText)) ?? [];
      },
    }),
  );
  for (const doc of vscode.workspace.textDocuments) open(doc);
}

module.exports = { activate };
