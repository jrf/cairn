// Search the cairn library and open a bookmark. Runs as the toolbar popup
// (search shortcut, or the Add/Edit | Search switch in the save popup) and
// as an ordinary tab (search.html?q=… from the address bar when nothing
// matched).

import { ask, isSaveable } from "./cairn.js";

const $ = (id) => document.getElementById(id);
const LIMIT = 30;
const DEBOUNCE_MS = 60;

const state = {
  results: [],
  selected: 0,
  // Replies can arrive out of order; only the newest request may render.
  sequence: 0,
  timer: null,
};

const params = new URLSearchParams(location.search);
const asPopup = !params.has("tab");
if (!asPopup) document.body.classList.add("in-tab");

// In the popup, the Add/Edit | Search switch returns to the current tab's
// save (or edit) view. A tab opened from the address bar has no view to go
// back to, so it has no switch.
$("switch").hidden = !asPopup;
const from = params.get("from") === "edit" ? "Edit" : "Add";
$("back").textContent = from;
$("back").title = `Back to ${from === "Edit" ? "editing" : "saving"} this page (alt+←)`;
function back() {
  location.href = "popup.html";
}
$("back").addEventListener("click", (event) => {
  event.preventDefault();
  back();
});
document.addEventListener("keydown", (event) => {
  if (asPopup && event.altKey && event.key === "ArrowLeft") {
    event.preventDefault();
    back();
  }
});

const initial = params.get("q") || "";
$("query").value = initial;
$("query").focus();
search(initial);

$("query").addEventListener("input", () => {
  clearTimeout(state.timer);
  state.timer = setTimeout(() => search($("query").value), DEBOUNCE_MS);
});

$("query").addEventListener("keydown", (event) => {
  if (event.key === "ArrowDown" || (event.ctrlKey && event.key === "n")) {
    event.preventDefault();
    select(state.selected + 1);
  } else if (event.key === "ArrowUp" || (event.ctrlKey && event.key === "p")) {
    event.preventDefault();
    select(state.selected - 1);
  } else if (event.key === "Enter") {
    event.preventDefault();
    const hit = state.results[state.selected];
    if (hit) open(hit, event.metaKey || event.ctrlKey ? "new-tab" : "current");
  } else if (event.key === "Escape" && asPopup) {
    window.close();
  }
});

async function search(query) {
  const sequence = ++state.sequence;
  let reply;
  try {
    reply = await ask({ type: "search", query, limit: LIMIT });
  } catch (error) {
    if (sequence === state.sequence) showProblem(error.message);
    return;
  }
  if (sequence !== state.sequence) return;
  $("problem").hidden = true;
  state.results = reply.results;
  state.selected = 0;
  render(query, reply.total);
}

function render(query, total) {
  const shown = state.results.length;
  // An empty query lists the newest bookmarks under a heading; a search
  // shows how many matched.
  $("list-label").hidden = Boolean(query.trim()) || shown === 0;
  $("count").textContent = !query.trim()
    ? ""
    : total > shown
      ? `${shown} of ${total}`
      : `${total}`;

  const empty = $("empty");
  empty.hidden = shown > 0;
  empty.textContent = query.trim() ? "No bookmarks match." : "No bookmarks yet.";

  $("results").replaceChildren(...state.results.map(renderHit));
  select(0);
}

function renderHit(hit, index) {
  const item = document.createElement("li");
  item.role = "option";
  item.id = `hit-${index}`;
  item.title = hit.url;

  const title = document.createElement("div");
  title.className = "hit-title";
  title.textContent = hit.title || hit.url;

  const meta = document.createElement("div");
  meta.className = "hit-meta";
  const site = document.createElement("span");
  site.textContent = hit.site || hostOf(hit.url);
  meta.append(site);
  for (const tag of hit.tags) {
    const chip = document.createElement("button");
    chip.type = "button";
    chip.className = "hit-tag";
    chip.textContent = tag;
    chip.title = `Only bookmarks tagged ${tag}`;
    chip.addEventListener("click", (event) => {
      event.stopPropagation();
      narrowToTag(tag);
    });
    meta.append(chip);
  }

  item.append(title, meta);
  item.addEventListener("mousemove", () => {
    if (state.selected !== index) select(index);
  });
  item.addEventListener("click", (event) => {
    open(hit, event.metaKey || event.ctrlKey ? "new-tab" : "current");
  });
  item.addEventListener("auxclick", (event) => {
    if (event.button === 1) open(hit, "new-tab");
  });
  return item;
}

function narrowToTag(tag) {
  const query = $("query");
  const words = query.value.split(/\s+/).filter(Boolean);
  if (!words.includes(`#${tag}`)) words.push(`#${tag}`);
  query.value = `${words.join(" ")} `;
  query.focus();
  search(query.value);
}

function select(index) {
  const items = $("results").children;
  if (!items.length) {
    $("query").removeAttribute("aria-activedescendant");
    return;
  }
  state.selected = Math.max(0, Math.min(index, items.length - 1));
  for (const [i, item] of [...items].entries()) {
    item.classList.toggle("selected", i === state.selected);
    item.setAttribute("aria-selected", String(i === state.selected));
  }
  const current = items[state.selected];
  current.scrollIntoView({ block: "nearest" });
  $("query").setAttribute("aria-activedescendant", current.id);
}

/** Open in the current tab (replacing it) or a new background tab. */
async function open(hit, where) {
  if (!isSaveable(hit.url)) {
    showProblem(`Not a web page, so it can't be opened from here: ${hit.url}`);
    return;
  }
  if (where === "new-tab") {
    await chrome.tabs.create({ url: hit.url, active: false });
    return;
  }
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (tab) await chrome.tabs.update(tab.id, { url: hit.url });
  else await chrome.tabs.create({ url: hit.url });
  if (asPopup) window.close();
}

function hostOf(url) {
  try {
    return new URL(url).hostname.replace(/^www\./, "");
  } catch {
    return "";
  }
}

function showProblem(message) {
  const problem = $("problem");
  problem.hidden = false;
  problem.replaceChildren(
    ...message.split(/(`[^`]+`)/).map((part) => {
      if (part.startsWith("`") && part.endsWith("`")) {
        const code = document.createElement("code");
        code.textContent = part.slice(1, -1);
        return code;
      }
      return document.createTextNode(part);
    }),
  );
}
