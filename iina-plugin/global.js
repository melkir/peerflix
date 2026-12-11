// The search window, and the players it opens on peerflix's streams.
// peerflix does the searching and streaming; see its docs/json.md.

const { global, http, menu, preferences, standaloneWindow: win, utils } = iina;

// The peerflix this plugin works with, of the same release; cargo release
// bumps it with the plugin's version.
const VERSION = "0.11.0";

// How often the streams' status is shown anew, in milliseconds.
const POLL = 1000;

// How many polls in a row a stream's peerflix can miss before it's taken to
// be gone, as when its download failed.
const MISSES = 3;

// Where peerflix is looked for when its preference is empty. Apps started
// from the Dock don't get the shell's PATH. mise's shim comes last, as it
// only runs outside a shell when mise has a global version set.
const CANDIDATES = [
  "peerflix",
  "~/.cargo/bin/peerflix",
  "/opt/homebrew/bin/peerflix",
  "/usr/local/bin/peerflix",
  "~/.local/share/mise/shims/peerflix",
];

// Runs a command, "$@", in the background and prints the first line it
// writes, as soon as it's written, so that a stream peerflix keeps serving
// doesn't hold up exec, which runs one command at a time. If the command
// exits without writing a line, prints its errors and exits with its status;
// if it writes nothing for two minutes, such as a magnet no one seeds, stops
// it.
const FIRST_LINE = `
out=$(/usr/bin/mktemp) err=$(/usr/bin/mktemp)
"$@" >"$out" 2>"$err" &
pid=$!
i=0
while [ $(/usr/bin/wc -l <"$out") -eq 0 ]; do
  if ! kill -0 $pid 2>/dev/null; then
    wait $pid
    status=$?
    # It may have written its line since it was looked for.
    [ $(/usr/bin/wc -l <"$out") -gt 0 ] && break
    /bin/cat "$err" >&2
    /bin/rm -f "$out" "$err"
    exit $(( status == 0 ? 1 : status ))
  fi
  if [ $i -ge 1200 ]; then
    kill $pid
    echo "error: peerflix got nothing for two minutes" >&2
    /bin/rm -f "$out" "$err"
    exit 1
  fi
  i=$((i + 1))
  /bin/sleep 0.1
done
/usr/bin/head -n 1 "$out"
/bin/rm -f "$out" "$err"
`;

// The id of the search window's pick being started, if any. A newer pick, or
// the window giving it up, replaces it, and a stream started for a pick that
// isn't current is stopped rather than played.
let current = null;
// The streams players were opened on, each a name, the torrent's source, a
// control URL, the latest status and how many polls in a row its peerflix
// didn't answer, by player ID, until the player closes, the stream is
// stopped or its peerflix is gone.
const streams = new Map();
// Whether the streams' status is being sent to their players and the search
// window.
let watching = false;

// Counts searches, so that a slow one can't replace a newer one's results.
let searches = 0;

menu.addItem(menu.item("Search Torrents…", showWindow));

function showWindow() {
  win.loadFile("search.html");
  // IINA adds " — peerflix", the plugin's name.
  win.setProperty({ title: "Search Torrents", resizable: true, hideTitleBar: false });
  win.setFrame(560, 640);
  win.onMessage("search", search);
  win.onMessage("open", open);
  win.onMessage("cancel", () => (current = null));
  win.onMessage("pause", ({ id }) => togglePause(id));
  win.onMessage("stop", ({ id }) => stopStream(id));
  win.open();
}

// The peerflix found and checked to be VERSION, which another found replaces.
let checked = null;

// Returns the peerflix to run, the one its preference names or the first of
// CANDIDATES there is, once it's checked to be VERSION.
async function findPeerflix() {
  const path = preferences.get("peerflix_path");
  const bin = (path ? [path] : CANDIDATES)
    .map((p) => (p.startsWith("~") ? utils.resolvePath(p) : p))
    .find((p) => utils.fileInPath(p));
  if (!bin) {
    throw new Error("peerflix wasn't found; set its path in the plugin's preferences.");
  }
  if (bin === checked) return bin;
  const res = await utils.exec("/bin/sh", ["-c", '"$@"', "sh", bin, "--version"]);
  // "peerflix 0.7.0", or "peerflix v0.7.0" from a release.
  const version = res.stdout.trim().split(" ").pop().replace(/^v/, "");
  if (res.status !== 0 || version !== VERSION) {
    throw new Error(
      `${bin} is peerflix ${version || "of an unknown version"}; this plugin needs peerflix ` +
        `${VERSION}. Update it, or set its path in the plugin's preferences.`
    );
  }
  checked = bin;
  return bin;
}

// Runs peerflix with args and returns the first line it writes, leaving it
// running if it doesn't exit. Throws peerflix's error when it fails.
async function run(args) {
  const bin = await findPeerflix();
  const res = await onMain(utils.exec("/bin/sh", ["-c", FIRST_LINE, "sh", bin, ...args]));
  if (res.status !== 0) {
    // The first error line says what went wrong; later ones tend to be
    // advice, as with mise's shim.
    const lines = res.stderr.trim().split("\n");
    const line = lines.find((l) => /error/i.test(l)) || lines[lines.length - 1];
    throw new Error(line.replace(/^error: /, "") || `peerflix exited with status ${res.status}.`);
  }
  return res.stdout;
}

// Sends data to the search window. IINA hands it over as JSON pasted into a
// template literal, unescaped, so a title with a backtick, a quote or a
// backslash would lose the message; percent-encoded, it has none of them.
function post(name, data) {
  win.postMessage(name, encodeURIComponent(JSON.stringify(data)));
}

async function search({ category, query }) {
  const id = ++searches;
  try {
    const { results, summary } = JSON.parse(await run(["--json", "-c", category, "--", query]));
    if (id !== searches) return;
    post("results", { category, query, results, summary });
  } catch (e) {
    if (id === searches) post("searchFailed", { category, query, text: e.message });
  }
}

function failed(pick, text) {
  if (pick !== current) return;
  current = null;
  post("failed", { pick, text });
}

// Plays the file at index of the torrent at source, in a new player. Without
// an index, lists the torrent's episodes for the search window to pick from,
// or plays its only one. A stream of the same torrent stops first; peerflix
// waits for it to let go of the torrent's files.
async function open({ pick, source, title, index = null }) {
  current = pick;
  const path = source.startsWith("~") ? utils.resolvePath(source) : source;
  let served;
  try {
    if (index == null) {
      const { episodes } = JSON.parse(await run(["--json", "--", path]));
      // peerflix searched for a .torrent file that isn't there.
      if (!episodes) throw new Error(`There's no torrent file at ${source}.`);
      if (pick !== current) return;
      if (episodes.length > 1) {
        current = null;
        return post("episodes", { pick, source, title, episodes });
      }
      index = episodes[0].index;
      post("progress", { pick, text: "Starting…" });
    }
    for (const [id, s] of streams) if (s.source === source) stopStream(id);
    served = JSON.parse(await run(["--json", "--index", String(index), "--", path]));
    if (pick !== current) return stopPeerflix(served.control);
    const id = global.createPlayerInstance({ url: served.url, label: "peerflix", enablePlugins: true });
    // The player's main.js has run by now, though its video may not have
    // loaded.
    global.postMessage(id, "subtitles", served.subtitles);
    streams.set(id, { name: served.name, source, control: served.control, status: null, misses: 0 });
  } catch (e) {
    if (served) stopPeerflix(served.control);
    return failed(pick, e.message);
  }
  current = null;
  post("started", { pick });
  watch();
}

// Settles as promise does, on the main thread, where IINA must create
// players and touch windows: its http settles off it, and timers fire on it.
function onMain(promise) {
  return promise.finally(() => sleep(0));
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

// The JSON peerflix answered with.
function body(res) {
  return res.data || JSON.parse(res.text);
}

// Stops the peerflix at control.
function stopPeerflix(control) {
  http.delete(control, {}).catch(() => {});
}

// Sends each stream's status to its player, and all of them to the search
// window, anew every POLL until none is left.
async function watch() {
  if (watching) return;
  watching = true;
  while (streams.size) {
    for (const [id, stream] of streams) await refresh(id, stream);
    showStreams();
    await sleep(POLL);
  }
  showStreams();
  watching = false;
}

// Asks peerflix for stream's status, and sends it to its player, id. A
// peerflix that's gone, as once its download failed, takes its stream with
// it; the player keeps showing the last status it got.
async function refresh(id, stream) {
  try {
    stream.status = body(await onMain(http.get(stream.control, {})));
    stream.misses = 0;
    global.postMessage(id, "status", stream.status);
  } catch {
    stream.status = null;
    if (++stream.misses >= MISSES) streams.delete(id);
  }
}

// Sends the streams whose status is known to the search window, each with how
// it's going and whether it can be paused.
function showStreams() {
  const shown = [];
  for (const [id, { name, status }] of streams) {
    if (!status) continue;
    const paused = status.state === "paused";
    shown.push({ id, name, text: status.text, paused, pausable: status.pausable });
  }
  post("streams", shown);
}

// Pauses the download of the stream player id plays, or resumes it, from
// the player's menu or the search window, and shows it straight away.
async function togglePause(id) {
  const stream = streams.get(id);
  if (!stream?.status?.pausable) return;
  const action = stream.status.state === "paused" ? "resume" : "pause";
  try {
    await onMain(http.put(`${stream.control}?${action}`, {}));
  } catch {
    // Such as pausing twice from both places at once; the status tells.
  }
  await refresh(id, stream);
  showStreams();
}

// Stops the stream player id plays, closing the player unless it's closing
// already.
function stopStream(id, closing = false) {
  const stream = streams.get(id);
  if (!stream) return;
  streams.delete(id);
  stopPeerflix(stream.control);
  if (!closing) global.postMessage(id, "stop", null);
  showStreams();
}

global.onMessage("pause", (_, player) => togglePause(parseInt(player, 10)));

// A player that closes is done with its stream. Should this not get through,
// peerflix still stops on its own once no player has been connected for 30
// seconds. IINA names the players it opens for plugins "<id>-<plugin
// identifier>".
global.onMessage("closed", (_, player) => stopStream(parseInt(player, 10), true));
