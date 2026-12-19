import { execFileSync } from 'child_process';
import fs from 'fs';
import path from 'path';
import { fileURLToPath } from 'url';

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

function resolveServerBinary() {
  const exe = process.platform === 'win32' ? 'virtualtabletop-server.exe' : 'virtualtabletop-server';
  const releaseBin = path.join(repoRoot, 'server', 'target', 'release', exe);
  if(fs.existsSync(releaseBin))
    return releaseBin;
  const debugBin = path.join(repoRoot, 'server', 'target', 'debug', exe);
  if(fs.existsSync(debugBin))
    return debugBin;
  return exe;
}

// A save is migrated every time it is loaded, so what the validator has to judge is
// the state the file updater produces and not the JSON on disk: a game written years
// ago still says what it said then, and edit mode - where these checks are shown -
// only ever sees the migrated version. A file the updater refuses (one written by a
// newer version) is validated the way it was written.
export function readUpdatedGameFile(filePath) {
  const state = JSON.parse(fs.readFileSync(filePath, 'utf8'));
  if(!state || typeof state._meta != 'object' || state._meta === null)
    return state;
  try {
    const out = execFileSync(resolveServerBinary(), [ '--update-gamefile', filePath ], {
      encoding: 'utf8',
      maxBuffer: 50 * 1024 * 1024,
      stdio: [ 'ignore', 'pipe', 'ignore' ]
    });
    return JSON.parse(out);
  } catch(e) {
    return state;
  }
}
