const element = (id) => document.getElementById(id);
const codeField = element("code");
const form = element("review-form");
const approval = element("approval");
const approveButton = element("approve");
const reviewButton = element("review-button");
const items = element("items");
const moreFiles = element("files-more");
const itemMenu = element("item-menu");
const newMenu = element("new-menu");
const searchInput = element("search");
const touch = window.matchMedia("(hover: none)");
let reviewedCode = "";
let personal = false;
let uploadLimit = null;
let singleUploadLimit = null;
let route = { view: "drive", folder: "", q: "" };
let listing = { folders: [], files: [], next: null };
let listRequest = 0;
let selected = null;
let menuTarget = null;
let layout = "list";

const messages = {
  invalid_user_code: "Enter the code in the format 0000-0000.",
  pairing_not_found: "This code has expired or was already used. Start a new connection on the device.",
  workspace_sign_in_required: "Sign in to LintDrive and refresh this page.",
  device_not_found: "This connection is already gone.",
  quota_exceeded: "There is not enough storage left for this file.",
  object_exists: "Something with this name is already here.",
  object_not_found: "This item is already gone.",
  invalid_object_name: "Names can’t contain / \\ : * ? \" < > |, or start or end with a space.",
  object_too_large: "This file is larger than one upload allows.",
  empty_upload: "This file is empty.",
  upload_mismatch: "The upload did not arrive intact. Try again.",
  upload_not_found: "This upload expired or was replaced. Try again.",
  too_many_uploads: "Too many uploads are in progress. Wait for one to finish.",
  uploads_busy: "The drive is busy with other uploads. Try again in a moment.",
  move_into_itself: "A folder can’t move into itself.",
  path_too_long: "The folder path would be too long there.",
  same_origin_required: "Refresh the page and try again.",
};

class RequestError extends Error {
  constructor(message, code) {
    super(message);
    this.code = code;
  }
}

function errorFor(status, code) {
  if (status === 413) return new RequestError("This file is too large for browser upload.", "object_too_large");
  return new RequestError(messages[code] || "The request failed. Try again.", code);
}

async function request(path, options) {
  const response = await fetch(path, options);
  if (!response.ok) {
    const result = await response.json().catch(() => ({}));
    throw errorFor(response.status, result.error);
  }
  return response;
}

async function api(path, body) {
  const response = await request(path, body === undefined ? {} : {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  const text = await response.text();
  return text ? JSON.parse(text) : null;
}

function notice(message, error = false) {
  const item = element("notice");
  item.textContent = message;
  item.dataset.error = String(error);
}

let toastTimer = 0;
function toast(message, error = false) {
  const item = element("toast");
  item.textContent = message;
  item.dataset.error = String(error);
  item.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { item.hidden = true; }, error ? 7000 : 4000);
}

function storageGet(key) {
  try { return localStorage.getItem(key); } catch { return null; }
}

function storageSet(key, value) {
  try { localStorage.setItem(key, value); } catch { /* Preferences are optional. */ }
}

// Formatting.

const bytesFormatter = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });

function formatBytes(bytes) {
  if (bytes === 0) return "0 bytes";
  for (const [size, unit] of [[1e12, "TB"], [1e9, "GB"], [1e6, "MB"], [1e3, "KB"]]) {
    if (bytes >= size) return `${bytesFormatter.format(bytes / size)} ${unit}`;
  }
  return `${bytesFormatter.format(bytes)} ${bytes === 1 ? "byte" : "bytes"}`;
}

const timeFormat = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const dayFormat = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short" });
const fullFormat = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short", year: "numeric" });

function formatDate(seconds) {
  if (!seconds) return "—";
  const date = new Date(seconds * 1000);
  const now = new Date();
  if (date.toDateString() === now.toDateString()) return timeFormat.format(date);
  if (date.getFullYear() === now.getFullYear()) return dayFormat.format(date);
  return fullFormat.format(date);
}

const types = [
  ["image", /\.(png|jpe?g|gif|webp|heic|heif|svg|bmp|tiff?|avif|raw|cr2|nef|dng)$/i],
  ["video", /\.(mp4|mov|m4v|mkv|webm|avi|wmv|mpe?g)$/i],
  ["audio", /\.(mp3|m4a|wav|flac|aac|ogg|opus|aiff?)$/i],
  ["pdf", /\.pdf$/i],
  ["sheet", /\.(xlsx?|csv|tsv|numbers|ods)$/i],
  ["doc", /\.(docx?|txt|md|rtf|pages|odt|key|pptx?)$/i],
  ["archive", /\.(zip|tar|gz|tgz|bz2|xz|7z|rar|dmg|iso)$/i],
  ["code", /\.(js|ts|tsx|jsx|rs|py|go|rb|java|c|cc|cpp|h|hpp|swift|kt|sh|json|ya?ml|toml|html|css|sql|ipynb)$/i],
];

function typeOf(item) {
  if (item.kind === "folder") return "folder";
  return types.find(([, pattern]) => pattern.test(item.name))?.[0] || "file";
}

function icon(name, className = "") {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", `icon ${className}`.trim());
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
  use.setAttribute("href", `#i-${name}`);
  svg.append(use);
  return svg;
}

// Paths. A file's name in the drive is its full path, with "/" between folders.

function join(folder, name) {
  return folder ? `${folder}/${name}` : name;
}

function parentOf(path) {
  const index = path.lastIndexOf("/");
  return index < 0 ? "" : path.slice(0, index);
}

function baseName(path) {
  return path.slice(path.lastIndexOf("/") + 1);
}

const reserved = /^(con|prn|aux|nul|com[1-9]|lpt[1-9])$/i;

function nameProblem(name) {
  if (!name) return "Enter a name.";
  if (name === "." || name === "..") return "Choose a different name.";
  if (/[/\\:*?"<>|\p{Cc}]/u.test(name)) return "Names can’t contain / \\ : * ? \" < > |.";
  if (name.startsWith(" ") || name.endsWith(" ")) return "Names can’t start or end with a space.";
  if (name.endsWith(".")) return "Names can’t end with a period.";
  if (reserved.test(name.split(".")[0].trimEnd())) return "This name is reserved by Windows. Choose another.";
  if (new TextEncoder().encode(name).length > 255) return "This name is too long.";
  return null;
}

function validPath(path) {
  return new TextEncoder().encode(path).length <= 1024
    && path.split("/").length <= 32
    && path.split("/").every((name) => nameProblem(name) === null);
}

function fileUrl(path) {
  return `/manage/api/objects/${encodeURIComponent(path)}`;
}

// Routing. The hash holds the view, folder and search, so Back works.

function parseRoute() {
  const params = new URLSearchParams(window.location.hash.slice(1));
  const view = params.get("view");
  return {
    view: ["drive", "recent", "search", "devices"].includes(view) ? view : (personal ? "drive" : "devices"),
    folder: params.get("folder") || "",
    q: params.get("q") || "",
  };
}

function href(next) {
  const params = new URLSearchParams({ view: next.view });
  if (next.view === "drive" && next.folder) params.set("folder", next.folder);
  if (next.view === "search") params.set("q", next.q);
  return `#${params}`;
}

function go(next, replace = false) {
  const target = href(next);
  if (replace) history.replaceState(null, "", target);
  else if (window.location.hash !== target) history.pushState(null, "", target);
  render();
}

window.addEventListener("hashchange", render);
window.addEventListener("popstate", render);

function render() {
  route = parseRoute();
  if (!personal) route.view = "devices";
  closeMenus();
  closeDrawer();
  for (const link of document.querySelectorAll(".nav a")) {
    if (link.dataset.view === route.view) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  element("files-view").hidden = route.view === "devices";
  element("devices-view").hidden = route.view !== "devices";
  if (route.view !== "search" && document.activeElement !== searchInput) searchInput.value = "";
  if (route.view === "search" && document.activeElement !== searchInput) searchInput.value = route.q;
  element("search-clear").hidden = searchInput.value === "";
  const titles = { drive: route.folder ? baseName(route.folder) : "My Drive", recent: "Recent", search: "Search results", devices: "Devices" };
  document.title = `${titles[route.view]} – LintDrive`;
  element("view-title").textContent = titles[route.view];
  if (route.view !== "devices") loadItems().catch((error) => toast(error.message, true));
}

function crumbs() {
  const nav = element("crumbs");
  nav.replaceChildren();
  if (route.view === "recent" || route.view === "search") {
    const title = document.createElement("span");
    title.className = "crumb-title";
    title.textContent = route.view === "recent" ? "Recent" : `Results for “${route.q}”`;
    nav.append(title);
    return;
  }
  const parts = route.folder ? route.folder.split("/") : [];
  const add = (label, folder, current) => {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = label;
    button.title = label;
    if (current) button.setAttribute("aria-current", "page");
    button.addEventListener("click", () => go({ view: "drive", folder }));
    addDropTarget(button, folder);
    nav.append(button);
  };
  add("My Drive", "", parts.length === 0);
  parts.forEach((part, index) => {
    nav.append(icon("chevron"));
    add(part, parts.slice(0, index + 1).join("/"), index === parts.length - 1);
  });
  // On a narrow screen the path scrolls; show its end.
  nav.scrollLeft = nav.scrollWidth;
}

// Listing.

async function loadItems(append = false) {
  const id = ++listRequest;
  const view = route.view;
  if (!append) {
    crumbs();
    element("loading").hidden = false;
    element("empty").hidden = true;
    moreFiles.hidden = true;
  }
  moreFiles.disabled = true;
  try {
    let result;
    if (view === "drive") {
      const params = new URLSearchParams({ folder: route.folder });
      if (append) params.set("after", listing.next);
      result = await api(`/manage/api/drive?${params}`);
    } else if (view === "recent") {
      result = await api("/manage/api/drive/recent");
    } else {
      result = await api(`/manage/api/drive/search?${new URLSearchParams({ q: route.q })}`);
    }
    if (id !== listRequest) return;
    const folders = (result.folders || []).map((folder) => ({ kind: "folder", ...folder }));
    const files = result.files.map((file) => ({ kind: "file", ...file }));
    listing = append
      ? { folders: listing.folders, files: listing.files.concat(files), next: result.next_after ?? null }
      : { folders, files, next: result.next_after ?? null };
    if (selected && !findItem(selected)) selected = null;
    draw();
  } finally {
    if (id === listRequest) {
      element("loading").hidden = true;
      moreFiles.disabled = false;
    }
  }
}

function findItem(path) {
  return listing.folders.find((item) => item.path === path) || listing.files.find((item) => item.path === path);
}

function draw() {
  items.className = `items ${layout}${route.view === "drive" ? "" : " search-results"}`;
  const entries = [];
  if (layout === "list") {
    const heading = document.createElement("div");
    heading.className = "heading";
    heading.setAttribute("aria-hidden", "true");
    for (const [label, className] of [["Name", "h-name"], [route.view === "recent" ? "Added" : "Modified", "h-modified"], ["Size", "h-size"], ["", ""]]) {
      const cell = document.createElement("span");
      cell.className = className;
      cell.textContent = label;
      heading.append(cell);
    }
    entries.push(heading);
  }
  const section = (label) => {
    const title = document.createElement("div");
    title.className = "section-label";
    title.textContent = label;
    return title;
  };
  if (layout === "grid" && listing.folders.length) entries.push(section("Folders"));
  entries.push(...listing.folders.map(itemRow));
  if (layout === "grid" && listing.folders.length && listing.files.length) entries.push(section("Files"));
  entries.push(...listing.files.map(itemRow));
  items.replaceChildren(...entries);
  const empty = listing.folders.length === 0 && listing.files.length === 0;
  items.hidden = empty;
  element("empty").hidden = !empty;
  if (empty) {
    const copy = {
      drive: route.folder ? ["This folder is empty", "Drop files or a folder here, or use New."] : ["Drop files here", "or use the New button to upload files and folders."],
      recent: ["No recent files", "Files you add appear here."],
      search: ["No matching files", "Try a different word, or check the spelling."],
    }[route.view];
    element("empty-title").textContent = copy[0];
    element("empty-detail").textContent = copy[1];
  }
  moreFiles.hidden = listing.next === null;
}

function itemRow(item) {
  const row = document.createElement("div");
  row.className = "item";
  row.setAttribute("role", "listitem");
  row.tabIndex = 0;
  row.dataset.kind = item.kind;
  row.dataset.path = item.path;
  row.setAttribute("aria-selected", String(selected === item.path));
  const type = typeOf(item);
  const preview = document.createElement("div");
  preview.className = "preview";
  preview.append(icon(type, `type ${type}`));
  const name = document.createElement("div");
  name.className = "name";
  const label = document.createElement("div");
  label.className = "label";
  const title = document.createElement("span");
  title.textContent = item.name;
  title.title = item.name;
  const where = document.createElement("span");
  where.className = "path";
  where.textContent = parentOf(item.path) ? parentOf(item.path).replaceAll("/", " › ") : "My Drive";
  const sub = document.createElement("span");
  sub.className = "sub";
  const size = item.kind === "folder"
    ? `${item.files} ${item.files === 1 ? "file" : "files"}`
    : formatBytes(item.size_bytes);
  sub.textContent = item.kind === "folder" ? size : `${formatDate(item.modified_at)} · ${size}`;
  label.append(title, where, sub);
  name.append(icon(type, `type ${type}`), label);
  const modified = document.createElement("div");
  modified.className = "meta modified";
  modified.textContent = formatDate(item.modified_at);
  const bytes = document.createElement("div");
  bytes.className = "meta size";
  bytes.textContent = item.kind === "folder" ? (item.files ? formatBytes(item.size_bytes) : "—") : formatBytes(item.size_bytes);
  const more = document.createElement("button");
  more.type = "button";
  more.className = "icon-button more";
  more.setAttribute("aria-label", `More actions for ${item.name}`);
  more.setAttribute("aria-haspopup", "menu");
  more.append(icon("more"));
  more.addEventListener("click", (event) => {
    event.stopPropagation();
    select(item.path);
    const box = more.getBoundingClientRect();
    openItemMenu(item, box.right, box.bottom, true);
  });
  row.append(preview, name, modified, bytes, more);
  row.addEventListener("click", (event) => {
    if (touch.matches) {
      if (item.kind === "folder") open(item);
      else {
        // Keep the document's outside-click handler from closing the menu at once.
        event.stopPropagation();
        select(item.path);
        const box = more.getBoundingClientRect();
        openItemMenu(item, box.right, box.bottom, true);
      }
      return;
    }
    select(item.path);
  });
  row.addEventListener("dblclick", () => open(item));
  row.addEventListener("contextmenu", (event) => {
    event.preventDefault();
    select(item.path);
    openItemMenu(item, event.clientX, event.clientY, false);
  });
  row.addEventListener("keydown", (event) => {
    if (event.target !== row) return;
    if (event.key === "Enter") open(item);
    else if (event.key === "Delete" || event.key === "Backspace") remove(item);
    else if (event.key === "F2") rename(item);
    else if (event.key === "ContextMenu" || (event.shiftKey && event.key === "F10")) {
      event.preventDefault();
      const box = row.getBoundingClientRect();
      openItemMenu(item, box.left + 48, box.bottom, false);
    }
  });
  if (item.kind === "folder") addDropTarget(row, item.path);
  return row;
}

function select(path) {
  selected = path;
  for (const row of items.querySelectorAll(".item")) {
    row.setAttribute("aria-selected", String(row.dataset.path === path));
  }
}

function open(item) {
  if (item.kind === "folder") go({ view: "drive", folder: item.path });
  else download(item);
}

function download(item) {
  const link = document.createElement("a");
  link.href = fileUrl(item.path);
  link.download = item.name;
  document.body.append(link);
  link.click();
  link.remove();
}

// Menus.

function placeMenu(menu, x, y, alignRight) {
  menu.hidden = false;
  const { width, height } = menu.getBoundingClientRect();
  const left = Math.max(8, Math.min(alignRight ? x - width : x, window.innerWidth - width - 8));
  const top = y + height + 8 > window.innerHeight ? Math.max(8, y - height - (alignRight ? 40 : 0)) : y;
  menu.style.left = `${left}px`;
  menu.style.top = `${top}px`;
}

function openItemMenu(item, x, y, alignRight) {
  closeMenus();
  menuTarget = item;
  itemMenu.querySelector('[data-action="open"]').hidden = item.kind !== "folder";
  itemMenu.querySelector('[data-action="download"]').hidden = item.kind !== "file";
  placeMenu(itemMenu, x, y, alignRight);
  itemMenu.querySelector("button:not([hidden])").focus();
}

function closeMenus() {
  itemMenu.hidden = true;
  newMenu.hidden = true;
  element("new-button").setAttribute("aria-expanded", "false");
  element("new-wrap").classList.remove("floating");
}

itemMenu.addEventListener("click", (event) => {
  const button = event.target.closest("button[data-action]");
  if (!button || !menuTarget) return;
  const item = menuTarget;
  closeMenus();
  ({ open, download, rename, move, delete: remove })[button.dataset.action](item);
});

function menuKeys(menu) {
  menu.addEventListener("keydown", (event) => {
    const buttons = [...menu.querySelectorAll("button:not([hidden])")];
    const index = buttons.indexOf(document.activeElement);
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const step = event.key === "ArrowDown" ? 1 : -1;
      buttons[(index + step + buttons.length) % buttons.length].focus();
    }
  });
}
menuKeys(itemMenu);
menuKeys(newMenu);

document.addEventListener("click", (event) => {
  if (!event.target.closest(".menu") && !event.target.closest("#new-button") && !event.target.closest("#fab")) closeMenus();
  if (!event.target.closest(".item") && !event.target.closest(".menu") && !event.target.closest("dialog")) select(null);
});
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") closeMenus();
});
window.addEventListener("resize", closeMenus);
element("content").addEventListener("scroll", closeMenus, { passive: true });

function toggleNewMenu(floating) {
  const wasOpen = !newMenu.hidden;
  closeMenus();
  if (wasOpen) return;
  element("new-wrap").classList.toggle("floating", floating);
  newMenu.classList.toggle("floating", floating);
  newMenu.style.left = "";
  newMenu.style.top = "";
  newMenu.hidden = false;
  element("new-button").setAttribute("aria-expanded", "true");
  newMenu.querySelector("button").focus();
}

element("new-button").addEventListener("click", () => toggleNewMenu(false));
element("fab").addEventListener("click", () => toggleNewMenu(true));
newMenu.addEventListener("click", (event) => {
  const button = event.target.closest("button[data-new]");
  if (!button) return;
  closeMenus();
  if (button.dataset.new === "folder") newFolder();
  else element(button.dataset.new === "files" ? "file-picker" : "folder-picker").click();
});

// Drawer on narrow screens.

function closeDrawer() {
  element("sidebar").classList.remove("open");
  element("scrim").hidden = true;
  element("menu-button").setAttribute("aria-expanded", "false");
}

element("menu-button").addEventListener("click", () => {
  element("sidebar").classList.add("open");
  element("scrim").hidden = false;
  element("menu-button").setAttribute("aria-expanded", "true");
  element("sidebar").querySelector("a:not([hidden])").focus();
});
element("scrim").addEventListener("click", closeDrawer);

// Dialogs.

for (const close of document.querySelectorAll("dialog [data-close]")) {
  close.addEventListener("click", () => close.closest("dialog").close());
}

function askName(title, action, value, check) {
  const dialog = element("name-dialog");
  const input = element("name-input");
  const error = element("name-error");
  element("name-title").textContent = title;
  element("name-submit").textContent = action;
  input.value = value;
  error.textContent = "";
  dialog.showModal();
  input.focus();
  const dot = value.lastIndexOf(".");
  input.setSelectionRange(0, dot > 0 ? dot : value.length);
  return new Promise((resolve) => {
    const submit = async (event) => {
      event.preventDefault();
      const name = input.value.trim();
      const problem = nameProblem(name);
      if (problem) {
        error.textContent = problem;
        return;
      }
      element("name-submit").disabled = true;
      try {
        await check(name);
        cleanup();
        dialog.close();
        resolve(name);
      } catch (failure) {
        error.textContent = failure.message;
      } finally {
        element("name-submit").disabled = false;
      }
    };
    const cancel = () => {
      cleanup();
      resolve(null);
    };
    const cleanup = () => {
      element("name-form").removeEventListener("submit", submit);
      dialog.removeEventListener("close", cancel);
    };
    element("name-form").addEventListener("submit", submit);
    dialog.addEventListener("close", cancel);
  });
}

function confirmDelete(item) {
  const dialog = element("confirm-dialog");
  element("confirm-title").textContent = `Delete ${item.kind === "folder" ? "folder" : "file"}?`;
  element("confirm-detail").textContent = item.kind === "folder"
    ? `“${item.name}” and the ${item.files} ${item.files === 1 ? "file" : "files"} inside it will be deleted for good.`
    : `“${item.name}” will be deleted for good.`;
  dialog.returnValue = "";
  dialog.showModal();
  element("confirm-submit").focus();
  return new Promise((resolve) => {
    dialog.addEventListener("close", () => resolve(dialog.returnValue === "delete"), { once: true });
  });
}
element("confirm-submit").value = "delete";

async function newFolder() {
  if (route.view !== "drive") go({ view: "drive", folder: "" });
  const folder = route.folder;
  const name = await askName("New folder", "Create", "Untitled folder", (value) =>
    api("/manage/api/drive/folders", { path: join(folder, value) }));
  if (name === null) return;
  toast(`Created “${name}”.`);
  await reload();
}

async function rename(item) {
  const name = await askName("Rename", "Rename", item.name, (value) =>
    value === item.name ? null : api("/manage/api/drive/move", {
      from: item.path,
      to: join(parentOf(item.path), value),
      folder: item.kind === "folder",
    }));
  if (name === null || name === item.name) return;
  selected = join(parentOf(item.path), name);
  toast(`Renamed to “${name}”.`);
  await reload();
}

async function remove(item) {
  if (!(await confirmDelete(item))) return;
  try {
    const result = await api("/manage/api/drive/delete", { path: item.path, folder: item.kind === "folder" });
    toast(item.kind === "folder"
      ? `Deleted “${item.name}” and ${result.files} ${result.files === 1 ? "file" : "files"}.`
      : `Deleted “${item.name}”.`);
  } catch (error) {
    toast(error.message, true);
  }
  await reload();
}

let moveState = null;

async function showMoveFolder(folder) {
  moveState.folder = folder;
  const list = element("move-folders");
  const nav = element("move-crumbs");
  nav.replaceChildren();
  const parts = folder ? folder.split("/") : [];
  const crumb = (label, path, current) => {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = label;
    if (current) button.setAttribute("aria-current", "page");
    button.addEventListener("click", () => showMoveFolder(path));
    nav.append(button);
  };
  crumb("My Drive", "", parts.length === 0);
  parts.forEach((part, index) => {
    nav.append(icon("chevron"));
    crumb(part, parts.slice(0, index + 1).join("/"), index === parts.length - 1);
  });
  nav.scrollLeft = nav.scrollWidth;
  const item = moveState.item;
  const blocked = item.kind === "folder" && (folder === item.path || folder.startsWith(`${item.path}/`));
  const here = parentOf(item.path) === folder;
  element("move-submit").disabled = blocked || here;
  element("move-error").textContent = blocked ? "A folder can’t move into itself." : "";
  list.replaceChildren();
  const requestId = ++moveState.request;
  const result = await api(`/manage/api/drive?${new URLSearchParams({ folder })}`).catch((error) => {
    element("move-error").textContent = error.message;
    return { folders: [] };
  });
  if (requestId !== moveState.request) return;
  const buttons = result.folders.map((child) => {
    const button = document.createElement("button");
    button.type = "button";
    const label = document.createElement("span");
    label.textContent = child.name;
    button.append(icon("folder", "type folder"), label, icon("chevron"));
    button.disabled = item.kind === "folder" && child.path === item.path;
    button.addEventListener("click", () => showMoveFolder(child.path));
    return button;
  });
  if (buttons.length === 0) {
    const none = document.createElement("p");
    none.textContent = "No folders here.";
    list.append(none);
  } else {
    list.append(...buttons);
  }
}

async function move(item) {
  const dialog = element("move-dialog");
  moveState = { item, folder: parentOf(item.path), request: 0 };
  element("move-title").textContent = `Move “${item.name}”`;
  dialog.showModal();
  await showMoveFolder(moveState.folder);
}

element("move-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const { item, folder } = moveState;
  element("move-submit").disabled = true;
  try {
    await api("/manage/api/drive/move", { from: item.path, to: join(folder, item.name), folder: item.kind === "folder" });
    element("move-dialog").close();
    selected = null;
    toast(`Moved “${item.name}” to ${folder ? `“${baseName(folder)}”` : "My Drive"}.`);
    await reload();
  } catch (error) {
    element("move-error").textContent = error.message;
    element("move-submit").disabled = false;
  }
});

async function reload() {
  await Promise.all([
    route.view === "devices" ? null : loadItems(),
    refreshQuota(),
  ]).catch((error) => toast(error.message, true));
}

// Uploads. Small files go through the portal in one request. Larger ones go
// straight to storage in parts after the portal reserves their space.

const queue = [];
let active = 0;
let reloadTimer = 0;
const CONCURRENT_UPLOADS = 3;

function addUploads(entries, folder) {
  const skipped = [];
  for (const { file, relative } of entries) {
    if (baseName(relative) === ".DS_Store") continue;
    const path = join(folder, relative);
    const row = uploadRow(baseName(relative), file);
    if (!validPath(path)) {
      skipped.push(relative);
      setUpload(row, "error", messages.invalid_object_name);
      continue;
    }
    if (uploadLimit !== null && file.size > uploadLimit) {
      setUpload(row, "error", `Larger than ${formatBytes(uploadLimit)}.`);
      continue;
    }
    queue.push({ file, path, row });
  }
  pump();
}

function uploadRow(name, file) {
  const panel = element("uploads");
  panel.hidden = false;
  const row = document.createElement("li");
  const title = document.createElement("strong");
  title.textContent = name;
  title.title = name;
  const state = document.createElement("span");
  state.className = "state";
  const bar = document.createElement("progress");
  bar.max = Math.max(file.size, 1);
  bar.value = 0;
  row.append(icon(typeOf({ kind: "file", name }), "type"), title, state, bar);
  element("upload-list").prepend(row);
  setUpload(row, "waiting", "Waiting");
  updateUploadTitle();
  return row;
}

function setUpload(row, state, text) {
  row.dataset.state = state;
  const label = row.querySelector(".state");
  label.textContent = text;
  if (state === "done") label.replaceChildren(icon("check", "done"));
  updateUploadTitle();
}

function updateUploadTitle() {
  const rows = [...element("upload-list").children];
  const running = rows.filter((row) => row.dataset.state === "waiting" || row.dataset.state === "sending").length;
  const done = rows.filter((row) => row.dataset.state === "done").length;
  const failed = rows.filter((row) => row.dataset.state === "error").length;
  element("uploads-title").textContent = running
    ? `Uploading ${running} ${running === 1 ? "item" : "items"}`
    : `${done} ${done === 1 ? "upload" : "uploads"} complete${failed ? `, ${failed} failed` : ""}`;
}

function pump() {
  while (active < CONCURRENT_UPLOADS && queue.length) {
    const job = queue.shift();
    active++;
    uploadOne(job).finally(() => {
      active--;
      clearTimeout(reloadTimer);
      reloadTimer = setTimeout(reload, 400);
      pump();
    });
  }
}

function alternative(path, attempt) {
  const folder = parentOf(path);
  const name = baseName(path);
  const dot = name.lastIndexOf(".");
  const [stem, extension] = dot > 0 ? [name.slice(0, dot), name.slice(dot)] : [name, ""];
  return join(folder, `${stem} (${attempt})${extension}`);
}

async function uploadOne({ file, path, row }) {
  const progress = row.querySelector("progress");
  const onProgress = (sent) => {
    progress.value = sent;
    setUpload(row, "sending", `${Math.floor((sent / Math.max(file.size, 1)) * 100)}%`);
  };
  setUpload(row, "sending", "0%");
  // Like a desktop, a second copy with the same name gets a number.
  for (let attempt = 0; attempt < 20; attempt++) {
    const target = attempt === 0 ? path : alternative(path, attempt);
    if (attempt > 0 && !validPath(target)) break;
    try {
      if (singleUploadLimit !== null && file.size > singleUploadLimit) await uploadInParts(target, file, onProgress);
      else await uploadWhole(target, file, onProgress);
      progress.value = progress.max;
      if (target !== path) row.querySelector("strong").textContent = baseName(target);
      setUpload(row, "done", "");
      return;
    } catch (error) {
      if (error.code === "object_exists") continue;
      setUpload(row, "error", error.message);
      return;
    }
  }
  setUpload(row, "error", messages.object_exists);
}

function send(method, url, body, onProgress, { credentials = true, json = false } = {}) {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open(method, url);
    xhr.withCredentials = credentials;
    if (json) xhr.setRequestHeader("Content-Type", "application/json");
    xhr.upload.addEventListener("progress", (event) => onProgress?.(event.loaded));
    xhr.addEventListener("load", () => {
      if (xhr.status >= 200 && xhr.status < 300) resolve(xhr);
      else {
        let code;
        try { code = JSON.parse(xhr.responseText).error; } catch { code = undefined; }
        const error = errorFor(xhr.status, code);
        error.status = xhr.status;
        reject(error);
      }
    });
    xhr.addEventListener("error", () => {
      const error = new RequestError("The upload was interrupted. Try again.", "network");
      error.status = 0;
      reject(error);
    });
    xhr.send(body);
  });
}

function uploadWhole(path, file, onProgress) {
  return send("PUT", fileUrl(path), file, onProgress);
}

const PART_ATTEMPTS = 4;

async function sendPart(url, part, onProgress) {
  for (let attempt = 1; ; attempt++) {
    try {
      // The link carries its own authorization and accepts exactly this many bytes.
      await send("PUT", url, part, onProgress, { credentials: false });
      return;
    } catch (error) {
      const retry = error.status === 0 || error.status >= 500 || error.status === 429;
      onProgress(0);
      if (!retry || attempt === PART_ATTEMPTS) throw new RequestError("The upload was interrupted. Try again.", "network");
    }
    await new Promise((resolve) => setTimeout(resolve, 1000 * 2 ** attempt));
  }
}

async function uploadInParts(path, file, onProgress) {
  const upload = await api("/manage/api/uploads", { name: path, size_bytes: file.size });
  const target = `/manage/api/uploads/${upload.id}`;
  const sent = new Array(upload.parts.length).fill(0);
  const report = () => onProgress(sent.reduce((total, bytes) => total + bytes, 0));
  let next = 0;
  let failed = false;
  // The space stays reserved only while this page keeps saying it is still sending.
  const cancel = () => fetch(target, { method: "DELETE", keepalive: true }).catch(() => {});
  const renewing = setInterval(() => fetch(`${target}/renew`, { method: "POST" }).catch(() => {}), 300000);
  window.addEventListener("pagehide", cancel);
  const worker = async () => {
    while (!failed && next < upload.parts.length) {
      const index = next++;
      const part = file.slice(index * upload.part_bytes, (index + 1) * upload.part_bytes);
      await sendPart(upload.parts[index], part, (bytes) => {
        sent[index] = bytes;
        report();
      });
      sent[index] = part.size;
      report();
    }
  };
  try {
    await Promise.all(Array.from({ length: Math.min(4, upload.parts.length) }, () =>
      worker().catch((error) => {
        failed = true;
        throw error;
      })));
    await request(`${target}/complete`, { method: "POST" });
  } catch (error) {
    cancel();
    throw error;
  } finally {
    clearInterval(renewing);
    window.removeEventListener("pagehide", cancel);
  }
}

function uploadFolder() {
  return route.view === "drive" ? route.folder : "";
}

element("file-picker").addEventListener("change", (event) => {
  addUploads([...event.target.files].map((file) => ({ file, relative: file.name })), uploadFolder());
  event.target.value = "";
});
element("folder-picker").addEventListener("change", (event) => {
  addUploads([...event.target.files].map((file) => ({ file, relative: file.webkitRelativePath || file.name })), uploadFolder());
  event.target.value = "";
});
element("uploads-close").addEventListener("click", () => {
  const list = element("upload-list");
  for (const row of [...list.children]) {
    if (row.dataset.state === "done" || row.dataset.state === "error") row.remove();
  }
  if (list.childElementCount === 0) element("uploads").hidden = true;
  else updateUploadTitle();
});

// Drag and drop: files or whole folders, onto the window or onto a folder.

function readEntries(reader) {
  return new Promise((resolve, reject) => reader.readEntries(resolve, reject));
}

async function collect(entry, prefix, out) {
  if (entry.isFile) {
    const file = await new Promise((resolve, reject) => entry.file(resolve, reject));
    out.push({ file, relative: prefix + entry.name });
  } else if (entry.isDirectory) {
    const reader = entry.createReader();
    for (let batch = await readEntries(reader); batch.length; batch = await readEntries(reader)) {
      for (const child of batch) await collect(child, `${prefix}${entry.name}/`, out);
    }
  }
}

async function dropped(transfer, folder) {
  const entries = [...transfer.items]
    .filter((item) => item.kind === "file")
    .map((item) => item.webkitGetAsEntry?.())
    .filter(Boolean);
  if (entries.length === 0) {
    addUploads([...transfer.files].map((file) => ({ file, relative: file.name })), folder);
    return;
  }
  const out = [];
  try {
    for (const entry of entries) await collect(entry, "", out);
  } catch {
    toast("Some dropped items could not be read.", true);
  }
  addUploads(out, folder);
}

const carriesFiles = (event) => personal && [...(event.dataTransfer?.types || [])].includes("Files");
let dragDepth = 0;
let dropFolder = null;

function showDrop(folder) {
  const label = folder === null ? uploadFolder() : folder;
  element("drop-target").textContent = `Drop to upload to ${label ? `“${baseName(label)}”` : "My Drive"}`;
  element("drop-overlay").hidden = false;
}

window.addEventListener("dragenter", (event) => {
  if (!carriesFiles(event)) return;
  event.preventDefault();
  dragDepth++;
  showDrop(dropFolder);
});
window.addEventListener("dragover", (event) => {
  if (!carriesFiles(event)) return;
  event.preventDefault();
  event.dataTransfer.dropEffect = "copy";
});
window.addEventListener("dragleave", (event) => {
  if (!carriesFiles(event)) return;
  dragDepth = Math.max(0, dragDepth - 1);
  if (dragDepth === 0) element("drop-overlay").hidden = true;
});
window.addEventListener("drop", (event) => {
  if (!carriesFiles(event)) return;
  event.preventDefault();
  dragDepth = 0;
  element("drop-overlay").hidden = true;
  const folder = dropFolder === null ? uploadFolder() : dropFolder;
  dropFolder = null;
  dropped(event.dataTransfer, folder);
});

function addDropTarget(target, folder) {
  target.addEventListener("dragenter", (event) => {
    if (!carriesFiles(event)) return;
    dropFolder = folder;
    target.classList.add("drop-here");
    showDrop(folder);
  });
  target.addEventListener("dragleave", (event) => {
    if (target.contains(event.relatedTarget)) return;
    target.classList.remove("drop-here");
    if (dropFolder === folder) {
      dropFolder = null;
      showDrop(null);
    }
  });
  target.addEventListener("drop", () => target.classList.remove("drop-here"));
}

// Search.

let searchTimer = 0;
searchInput.addEventListener("input", () => {
  clearTimeout(searchTimer);
  element("search-clear").hidden = searchInput.value === "";
  searchTimer = setTimeout(() => {
    const q = searchInput.value.trim();
    if (q) go({ view: "search", q }, route.view === "search");
    else if (route.view === "search") go({ view: "drive", folder: "" }, true);
  }, 250);
});
element("search-form").addEventListener("submit", (event) => {
  event.preventDefault();
  clearTimeout(searchTimer);
  const q = searchInput.value.trim();
  if (q) go({ view: "search", q }, route.view === "search");
});
element("search-clear").addEventListener("click", () => {
  searchInput.value = "";
  element("search-clear").hidden = true;
  if (route.view === "search") go({ view: "drive", folder: "" });
  searchInput.focus();
});

// Layout.

function setLayout(next) {
  layout = next;
  storageSet("lintdrive-layout", next);
  element("layout-list").setAttribute("aria-pressed", String(next === "list"));
  element("layout-grid").setAttribute("aria-pressed", String(next === "grid"));
  draw();
}
element("layout-list").addEventListener("click", () => setLayout("list"));
element("layout-grid").addEventListener("click", () => setLayout("grid"));
moreFiles.addEventListener("click", () => loadItems(true).catch((error) => toast(error.message, true)));

// Account, quota and devices.

function row(title, detail) {
  const item = document.createElement("div");
  item.className = "row";
  const content = document.createElement("div");
  const name = document.createElement("strong");
  const description = document.createElement("p");
  name.textContent = title;
  description.textContent = detail;
  content.append(name, description);
  item.append(content);
  return item;
}

function showQuota(quota) {
  element("usage").hidden = !quota;
  if (!quota) return;
  const meter = element("quota-meter");
  meter.max = quota.limit_bytes;
  meter.value = quota.limit_bytes - quota.available_bytes;
  element("quota-detail").textContent = `${formatBytes(quota.used_bytes)} of ${formatBytes(quota.limit_bytes)} used`;
  element("quota-remaining").textContent = quota.reserved_bytes > 0
    ? `${formatBytes(quota.available_bytes)} free · ${formatBytes(quota.reserved_bytes)} uploading`
    : `${formatBytes(quota.available_bytes)} free`;
}

async function refreshQuota() {
  const result = await api("/manage/api");
  showQuota(result.account_type === "personal" ? result.quota : null);
  return result;
}

async function refresh() {
  const result = await api("/manage/api");
  personal = result.account_type === "personal";
  document.body.classList.toggle("personal", personal);
  element("account").textContent = result.identity;
  element("sign-out").hidden = !result.uses_workos;
  element("workspace-label").textContent = personal ? "Personal workspace" : "LintDrive workspace";
  for (const id of ["nav-drive", "nav-recent", "new-wrap", "search-form", "fab"]) element(id).hidden = !personal;
  element("storage-card").hidden = personal;
  showQuota(personal ? result.quota : null);
  uploadLimit = personal && Number.isSafeInteger(result.upload_limit_bytes) && result.upload_limit_bytes > 0
    ? result.upload_limit_bytes
    : null;
  singleUploadLimit = personal && Number.isSafeInteger(result.single_upload_bytes)
    ? result.single_upload_bytes
    : uploadLimit;
  element("connect-command").textContent = result.origin === "https://drive.lintlabs.org"
    ? 'lintdrive-connect connect "My device"'
    : `lintdrive-connect connect ${result.origin} "My device"`;
  const storage = element("storage");
  storage.replaceChildren(...result.storage.map((item) => row(item.name, item.route)));
  const noStorage = element("storage-empty");
  noStorage.hidden = result.storage.length > 0;
  noStorage.textContent = "No storage locations are configured.";

  const devices = element("devices");
  devices.replaceChildren(...result.devices.map((device) => {
    const until = new Date(device.expires_at * 1000).toLocaleString();
    const entry = row(device.label, `Expires ${until}`);
    const revoke = document.createElement("button");
    revoke.type = "button";
    revoke.className = "small";
    revoke.textContent = "Disconnect";
    revoke.addEventListener("click", async () => {
      if (!window.confirm(`Disconnect ${device.label}?`)) return;
      revoke.disabled = true;
      try {
        await api(`/manage/api/devices/${encodeURIComponent(device.id)}/revoke`, {});
        await refresh();
      } catch (error) {
        notice(error.message, true);
        revoke.disabled = false;
      }
    });
    entry.append(revoke);
    return entry;
  }));
  const noDevices = element("devices-empty");
  noDevices.hidden = result.devices.length > 0;
  noDevices.textContent = "No devices are connected.";
}

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  notice("");
  reviewButton.disabled = true;
  try {
    const code = codeField.value.trim().toUpperCase();
    const device = await api("/manage/api/review", { user_code: code });
    reviewedCode = code;
    element("device-label").textContent = device.label;
    form.hidden = true;
    approval.hidden = false;
    approveButton.focus();
  } catch (error) {
    notice(error.message, true);
  } finally {
    reviewButton.disabled = false;
  }
});

function reset() {
  reviewedCode = "";
  approval.hidden = true;
  form.hidden = false;
  codeField.focus();
}

element("cancel").addEventListener("click", reset);
approveButton.addEventListener("click", async () => {
  approveButton.disabled = true;
  try {
    await api("/manage/api/approve", { user_code: reviewedCode });
    codeField.value = "";
    reset();
    notice("Approved. The device can now finish connecting.");
    setTimeout(() => refresh().catch((error) => notice(error.message, true)), 3500);
  } catch (error) {
    notice(error.message, true);
  } finally {
    approveButton.disabled = false;
  }
});

element("copy").addEventListener("click", async () => {
  try {
    await navigator.clipboard.writeText(element("connect-command").textContent);
    notice("Connection command copied.");
  } catch {
    notice("Select and copy the connection command above.", true);
  }
});

element("refresh").addEventListener("click", () => refresh().catch((error) => notice(error.message, true)));
element("sign-out").addEventListener("submit", async (event) => {
  event.preventDefault();
  try {
    const signOut = await api("/auth/logout", {});
    window.location.assign(signOut.next);
  } catch (error) {
    toast(error.message, true);
  }
});

// Start.

layout = storageGet("lintdrive-layout") === "grid" ? "grid" : "list";
element("layout-list").setAttribute("aria-pressed", String(layout === "list"));
element("layout-grid").setAttribute("aria-pressed", String(layout === "grid"));
const pairingCode = new URLSearchParams(window.location.hash.slice(1)).get("pair")
  || sessionStorage.getItem("lintdrive-pairing");
sessionStorage.removeItem("lintdrive-pairing");
const pairing = pairingCode && /^[A-F0-9]{4}-[A-F0-9]{4}$/.test(pairingCode);
refresh()
  .then(() => {
    if (pairing) {
      history.replaceState(null, "", `${window.location.pathname}${window.location.search}#view=devices`);
      codeField.value = pairingCode;
    }
    render();
    if (pairing) codeField.focus();
  })
  .catch((error) => {
    element("devices-view").hidden = false;
    notice(error.message, true);
  });
