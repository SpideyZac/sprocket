// The Sprocket extension: `sprk lsp` for the language, `sprk dap` for debugging.

const vscode = require("vscode");
const { LanguageClient } = require("vscode-languageclient/node");

let client;

function settings() {
  return vscode.workspace.getConfiguration("sprocket");
}

async function start() {
  const server = { command: settings().get("path", "sprk"), args: ["lsp"] };
  client = new LanguageClient(
    "sprocket",
    "Sprocket",
    { run: server, debug: server },
    {
      documentSelector: [{ scheme: "file", language: "sprocket" }],
      initializationOptions: { optimization: settings().get("optimization", "-O0") },
    },
  );
  await client.start();
}

exports.activate = async function (context) {
  context.subscriptions.push(
    vscode.debug.registerDebugAdapterDescriptorFactory("sprk", {
      createDebugAdapterDescriptor: () =>
        new vscode.DebugAdapterExecutable(settings().get("path", "sprk"), ["dap"]),
    }),
    // The server reads its settings when it starts, so a change restarts it.
    vscode.workspace.onDidChangeConfiguration(async (e) => {
      if (e.affectsConfiguration("sprocket")) {
        await client.stop();
        await start();
      }
    }),
  );
  await start();
};

exports.deactivate = function () {
  return client && client.stop();
};
