// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0
'use strict';

// The greet language, one statement per line:
//   # comment
//   say <text>             print <text>
//   send <agent> <text>    send <text> to an agent, using this Script node's wires
// `{name}` in <text> is replaced by the first run argument, or "world".

const { readFileSync } = require('node:fs');
const { spawnSync } = require('node:child_process');

class Failure extends Error {
  constructor(message, code) {
    super(message);
    this.code = code;
  }
}

function send(agent, text) {
  // The body goes on stdin so that no shell or option parser ever reads it.
  const sent = spawnSync('wheel', ['msg', agent, '--stdin'], {
    input: text,
    stdio: ['pipe', 'ignore', 'inherit'],
  });
  if (sent.error) throw new Failure(`cannot run wheel: ${sent.error.message}`, 1);
  if (sent.status !== 0) throw new Failure(`wheel msg to ${agent} failed`, sent.status ?? 1);
}

function run(source, name) {
  source.split('\n').forEach((raw, index) => {
    const line = raw.trim();
    if (line === '' || line.startsWith('#')) return;
    const fill = (text) => text.replaceAll('{name}', () => name);
    const say = /^say\s+(.+)$/.exec(line);
    if (say) {
      process.stdout.write(`${fill(say[1])}\n`);
      return;
    }
    const message = /^send\s+([a-z0-9][a-z0-9_-]{0,62})\s+(.+)$/.exec(line);
    if (message) {
      send(message[1], fill(message[2]));
      return;
    }
    throw new Failure(`line ${index + 1}: expected "say <text>" or "send <agent> <text>"`, 2);
  });
}

function main(argv) {
  const [separator, file, name = 'world'] = argv;
  if (separator !== '--' || file === undefined) {
    throw new Failure('usage: greet.cjs -- <file> [name]', 2);
  }
  run(readFileSync(file, 'utf8'), name);
}

try {
  main(process.argv.slice(2));
} catch (error) {
  process.stderr.write(`greet: ${error.message}\n`);
  process.exitCode = error instanceof Failure ? error.code : 1;
}
