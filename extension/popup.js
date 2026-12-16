// The popup: saves the current tab as soon as it opens, then lets you fix
// the title and tags. Edits are written when the popup closes (Done, Esc,
// or clicking away), so a single click on the toolbar icon is enough.

import { ask, describeTab, isSaveable } from "./cairn.js";

const $ = (id) => document.getElementById(id);

const state = {
  tab: null,
  bookmark: null, // { id, version, title, tags, ... } as cairn returned it
  tags: [],
  allTags: [], // [{ name, count }]
  removed: false,
  flushing: null,
};

main().catch((error) => showProblem(error.message));

async function main() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  state.tab = tab;
  if (!tab || !isSaveable(tab.url)) {
    setStatus("Nothing to save", "bad");
    showProblem("Only web pages (http and https) can be saved to cairn.");
    return;
  }

  const page = await describeTab(tab);
  let reply;
  try {
    reply = await ask({ type: "save", ...page });
  } catch (error) {
    setStatus("Not saved", "bad");
    showProblem(error.message);
    return;
  }

  state.bookmark = reply.bookmark;
  state.tags = [...reply.bookmark.tags];
  state.allTags = reply.tags || [];
  setStatus(reply.created ? "Saved to cairn" : "Already in cairn", "ok");
  $("saved-hint").textContent = reply.created
    ? ""
    : `added ${reply.bookmark.added || "earlier"}`;
  notifyBackground();
  render();
}

function render() {
  $("details").hidden = false;
  $("title").value = state.bookmark.title;
  renderTags();
  $("tag-input").focus();
}

function renderTags() {
  const box = $("tags");
  box.replaceChildren(
    ...state.tags.map((tag) => {
      const chip = document.createElement("span");
      chip.className = "tag";
      chip.textContent = tag;
      const remove = document.createElement("button");
      remove.type = "button";
      remove.title = `Remove ${tag}`;
      remove.setAttribute("aria-label", `Remove tag ${tag}`);
      remove.textContent = "×";
      remove.addEventListener("click", () => {
        state.tags = state.tags.filter((t) => t !== tag);
        renderTags();
        $("tag-input").focus();
      });
      chip.append(remove);
      return chip;
    }),
  );

  const unused = state.allTags.filter((t) => !state.tags.includes(t.name));
  $("tag-options").replaceChildren(
    ...unused.map((t) => {
      const option = document.createElement("option");
      option.value = t.name;
      option.label = `${t.count}`;
      return option;
    }),
  );
  renderSuggestions(unused);
}

/** The most-used tags, as one-click buttons, filtered by what is typed. */
function renderSuggestions(unused) {
  const typed = normalizeTag($("tag-input").value);
  const matches = unused
    .filter((t) => !typed || t.name.includes(typed))
    .sort((a, b) => b.count - a.count || a.name.localeCompare(b.name))
    .slice(0, 8);
  $("suggestions").replaceChildren(
    ...matches.map((t) => {
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = t.name;
      button.title = `${t.count} bookmarks`;
      button.addEventListener("click", () => addTag(t.name));
      return button;
    }),
  );
}

/** Same rules as cairn's `normalize_tag`, so chips match what is stored. */
function normalizeTag(raw) {
  return raw
    .trim()
    .split(/\s+/)
    .join("-")
    .toLowerCase()
    .replace(/&/g, "")
    .replace(/-+/g, "-")
    .replace(/^-|-$/g, "");
}

function addTag(raw) {
  const tag = normalizeTag(raw);
  if (tag && !state.tags.includes(tag)) state.tags.push(tag);
  $("tag-input").value = "";
  renderTags();
  $("tag-input").focus();
}

$("tag-input").addEventListener("keydown", (event) => {
  const input = event.target;
  if (event.key === "Enter" || event.key === "," || event.key === "Tab") {
    if (input.value.trim()) {
      event.preventDefault();
      addTag(input.value);
    } else if (event.key === "Enter") {
      event.preventDefault();
      finish();
    }
  } else if (event.key === "Backspace" && !input.value && state.tags.length) {
    state.tags.pop();
    renderTags();
  }
});

$("tag-input").addEventListener("input", () => {
  renderSuggestions(state.allTags.filter((t) => !state.tags.includes(t.name)));
});

$("title").addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    event.preventDefault();
    finish();
  }
});

document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") {
    event.preventDefault();
    finish();
  }
});

$("done").addEventListener("click", () => finish());

// Switch this popup to the search page; edits are saved first.
$("open-search").addEventListener("click", async (event) => {
  event.preventDefault();
  if (await flush()) location.href = "search.html";
});

$("remove").addEventListener("click", async () => {
  if (!state.bookmark) return;
  try {
    await ask({ type: "remove", id: state.bookmark.id });
    state.removed = true;
    setStatus("Moved to trash", "ok");
    $("details").hidden = true;
    notifyBackground();
    setTimeout(() => window.close(), 700);
  } catch (error) {
    showProblem(error.message);
  }
});

// Clicking outside the popup closes it without any event we can wait on,
// so pending edits are sent the moment the popup is hidden.
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "hidden") flush();
});

async function finish() {
  const ok = await flush();
  if (ok) window.close();
}

/** Send title/tag edits, if any. Resolves to false if they failed. */
function flush() {
  if (state.flushing) return state.flushing;
  state.flushing = (async () => {
    const pending = $("tag-input").value.trim();
    if (pending) addTag(pending);
    const update = pendingUpdate();
    if (!update) return true;
    try {
      const reply = await ask(update);
      state.bookmark = reply.bookmark;
      state.tags = [...reply.bookmark.tags];
      return true;
    } catch (error) {
      setStatus("Edits not saved", "bad");
      showProblem(error.message);
      return false;
    } finally {
      state.flushing = null;
    }
  })();
  return state.flushing;
}

function pendingUpdate() {
  const b = state.bookmark;
  if (!b || state.removed) return null;
  const title = $("title").value.trim();
  const sameTitle = !title || title === b.title;
  const sameTags =
    state.tags.length === b.tags.length && state.tags.every((t, i) => t === b.tags[i]);
  if (sameTitle && sameTags) return null;
  return {
    type: "update",
    id: b.id,
    version: b.version,
    title: sameTitle ? undefined : title,
    tags: state.tags,
  };
}

function setStatus(text, kind) {
  const status = $("status");
  status.textContent = text;
  status.className = kind || "";
}

function showProblem(message) {
  const problem = $("problem");
  problem.hidden = false;
  // Show `commands` from cairn's messages as code.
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

function notifyBackground() {
  if (!state.tab) return;
  chrome.runtime
    .sendMessage({ type: "refresh-badge", tabId: state.tab.id, url: state.tab.url })
    .catch(() => {});
}
