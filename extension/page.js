// Runs inside the tab (via chrome.scripting.executeScript) and returns what
// the page says about itself. Chrome already has the page loaded, logged in,
// so this works on intranet and SSO pages that cairn's own fetch cannot reach.
//
// Must stay self-contained: executeScript serialises the function, so it
// cannot use anything defined outside it.
export function readPage() {
  const meta = (selector) => {
    const el = document.querySelector(selector);
    const value = el && el.getAttribute("content");
    return value && value.trim() ? value.trim() : null;
  };
  const prop = (name) => meta(`meta[property="${name}"]`);
  const named = (name) => meta(`meta[name="${name}"]`);

  const authors = [named("author"), prop("article:author"), prop("book:author")]
    .filter(Boolean);
  // Readable text for cairn's reader view and full-text search. Capped so
  // a huge page cannot exceed the 1 MB native-messaging limit.
  const textSource =
    document.querySelector("article") ||
    document.querySelector("main") ||
    document.body;
  const text = textSource ? textSource.innerText.trim().slice(0, 200000) : "";

  return {
    title:
      prop("og:title") || prop("twitter:title") || named("title") ||
      document.title || null,
    description:
      prop("og:description") || prop("twitter:description") ||
      named("description") || null,
    site: prop("og:site_name"),
    authors,
    published:
      prop("article:published_time") || named("date") || named("pubdate") ||
      prop("og:updated_time"),
    canonical:
      (document.querySelector('link[rel="canonical"]') || {}).href || null,
    text: text || null,
  };
}
