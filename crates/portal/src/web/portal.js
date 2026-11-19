const element = (id) => document.getElementById(id);
const codeField = element("code");
const form = element("review-form");
const approval = element("approval");
const approveButton = element("approve");
const reviewButton = element("review-button");
const fileInput = element("upload-file");
const nameInput = element("upload-name");
const moreFiles = element("files-more");
let reviewedCode = "";
let nextFilePage = null;
let fileListRequest = 0;
let uploadLimit = null;
let singleUploadLimit = null;

const messages = {
  invalid_user_code: "Enter the code in the format 0000-0000.",
  pairing_not_found: "This code has expired or was already used. Start a new connection on the device.",
  workspace_sign_in_required: "Sign in to LintDrive and refresh this page.",
  device_not_found: "This connection is already gone.",
  quota_exceeded: "This file exceeds your available storage.",
  object_exists: "A file already uses this name. Choose a different name.",
  object_not_found: "This file is already gone.",
  invalid_object_name: "Choose a name with letters, numbers, periods, dashes, or underscores.",
  object_too_large: "This file is larger than one upload allows.",
  empty_upload: "This file is empty.",
  upload_mismatch: "The upload did not arrive intact. Try again.",
  upload_not_found: "This upload expired or was replaced. Try again.",
  too_many_uploads: "Too many uploads are in progress. Wait for one to finish.",
};

function notice(message, error = false) {
  const item = element("notice");
  item.textContent = message;
  item.dataset.error = String(error);
}

async function request(path, options) {
  const response = await fetch(path, options);
  if (!response.ok) {
    const result = await response.json().catch(() => ({}));
    if (response.status === 413) throw new Error("This file is too large for browser upload.");
    throw new Error(messages[result.error] || "The request failed. Try again.");
  }
  return response;
}

async function api(path, body) {
  const response = await request(path, body === undefined ? {} : {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  return response.status === 204 ? null : response.json();
}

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

const bytesFormatter = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });

function formatBytes(bytes) {
  if (bytes === 0) return "0 bytes";
  for (const [size, unit] of [[1e9, "GB"], [1e6, "MB"], [1e3, "KB"]]) {
    if (bytes >= size) return `${bytesFormatter.format(bytes / size)} ${unit}`;
  }
  return `${bytesFormatter.format(bytes)} ${bytes === 1 ? "byte" : "bytes"}`;
}

function showQuota(quota) {
  element("usage").hidden = !quota;
  if (!quota) return;
  element("quota-remaining").textContent = formatBytes(quota.available_bytes);
  const meter = element("quota-meter");
  meter.max = quota.limit_bytes;
  meter.value = quota.limit_bytes - quota.available_bytes;
  const reserved = quota.reserved_bytes > 0 ? ` · ${formatBytes(quota.reserved_bytes)} uploading` : "";
  element("quota-detail").textContent =
    `${formatBytes(quota.used_bytes)} used of ${formatBytes(quota.limit_bytes)}${reserved}`;
}

function fileNotice(message, error = false) {
  const status = element("file-notice");
  status.textContent = message;
  status.dataset.error = String(error);
}

function fileUrl(name) {
  return `/manage/api/objects/${encodeURIComponent(name)}`;
}

function fileRow(object) {
  const entry = row(object.name, formatBytes(object.size_bytes));
  const actions = document.createElement("div");
  actions.className = "file-actions";
  const download = document.createElement("a");
  download.className = "action small";
  download.href = fileUrl(object.name);
  download.download = object.name;
  download.textContent = "Download";
  download.setAttribute("aria-label", `Download ${object.name}`);
  const remove = document.createElement("button");
  remove.type = "button";
  remove.className = "small";
  remove.textContent = "Delete";
  remove.setAttribute("aria-label", `Delete ${object.name}`);
  remove.addEventListener("click", async () => {
    if (!window.confirm(`Delete ${object.name}?`)) return;
    remove.disabled = true;
    try {
      await request(fileUrl(object.name), { method: "DELETE" });
      fileNotice("File deleted.");
    } catch (error) {
      fileNotice(error.message, true);
      remove.disabled = false;
      return;
    }
    await refresh().catch(() => fileNotice("File deleted. Refresh to update your storage usage.", true));
  });
  actions.append(download, remove);
  entry.append(actions);
  return entry;
}

async function loadFiles(append = false) {
  const page = append ? `?after=${encodeURIComponent(nextFilePage)}` : "";
  const requestId = ++fileListRequest;
  moreFiles.disabled = true;
  try {
    const result = await api(`/manage/api/objects${page}`);
    if (requestId !== fileListRequest) return;
    nextFilePage = result.next_after ?? null;
    const entries = result.objects.map(fileRow);
    const list = element("file-list");
    if (append) list.append(...entries);
    else list.replaceChildren(...entries);
    element("file-empty").hidden = list.childElementCount > 0;
    element("file-empty").textContent = "No files yet.";
    moreFiles.hidden = nextFilePage === null;
  } finally {
    if (requestId === fileListRequest) moreFiles.disabled = false;
  }
}

async function refresh() {
  const result = await api("/manage/api");
  const personal = result.account_type === "personal";
  document.body.classList.toggle("personal", personal);
  element("account").textContent = result.identity;
  element("sign-out").hidden = !result.uses_workos;
  element("workspace-label").textContent = personal ? "Personal workspace" : "LintDrive workspace";
  element("workspace-title").textContent = personal ? "Your drive" : "Connections";
  element("files-card").hidden = !personal;
  element("storage-card").hidden = personal;
  showQuota(personal ? result.quota : null);
  uploadLimit = personal && Number.isSafeInteger(result.upload_limit_bytes) && result.upload_limit_bytes > 0
    ? result.upload_limit_bytes
    : null;
  singleUploadLimit = personal && Number.isSafeInteger(result.single_upload_bytes)
    ? result.single_upload_bytes
    : uploadLimit;
  element("upload-limit").hidden = uploadLimit === null;
  element("upload-limit").textContent = uploadLimit === null ? "" : `Up to ${formatBytes(uploadLimit)} per upload.`;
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
  if (personal) await loadFiles();
}

function updateUploadName() {
  const file = fileInput.files[0];
  element("upload-naming").hidden = !file;
  nameInput.disabled = !file;
  nameInput.value = file?.name ?? "";
}

const PART_ATTEMPTS = 4;

async function sendPart(url, part) {
  for (let attempt = 1; ; attempt++) {
    let retry = true;
    try {
      // The link carries its own authorization and accepts exactly this many bytes.
      const response = await fetch(url, {
        method: "PUT",
        body: part,
        credentials: "omit",
        referrerPolicy: "no-referrer",
      });
      if (response.ok) return;
      retry = response.status >= 500 || response.status === 429;
    } catch {
      // A dropped connection is worth another attempt.
    }
    if (!retry || attempt === PART_ATTEMPTS) throw new Error("The upload was interrupted. Try again.");
    await new Promise((resolve) => setTimeout(resolve, 1000 * 2 ** attempt));
  }
}

// Files too large for one request go straight to storage in parts. The portal
// reserves the space first and checks what arrived before the file appears.
async function uploadInParts(name, file) {
  const upload = await api("/manage/api/uploads", { name, size_bytes: file.size });
  const target = `/manage/api/uploads/${upload.id}`;
  let next = 0;
  let sent = 0;
  let failed = false;
  // The space stays reserved only while this page keeps saying it is still sending.
  const cancel = () => fetch(target, { method: "DELETE", keepalive: true }).catch(() => {});
  const renewing = setInterval(() => fetch(`${target}/renew`, { method: "POST" }).catch(() => {}), 300000);
  window.addEventListener("pagehide", cancel);
  const send = async () => {
    while (!failed && next < upload.parts.length) {
      const index = next++;
      const part = file.slice(index * upload.part_bytes, (index + 1) * upload.part_bytes);
      await sendPart(upload.parts[index], part);
      sent += part.size;
      fileNotice(`Uploading ${name}… ${Math.floor((sent / file.size) * 100)}%`);
    }
  };
  try {
    await Promise.all(Array.from({ length: Math.min(4, upload.parts.length) }, () =>
      send().catch((error) => {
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

fileInput.addEventListener("change", updateUploadName);
moreFiles.addEventListener("click", () => loadFiles(true).catch((error) => fileNotice(error.message, true)));
element("upload-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const file = fileInput.files[0];
  if (!file) return;
  if (uploadLimit !== null && file.size > uploadLimit) {
    fileNotice(`Choose a file of ${formatBytes(uploadLimit)} or less.`, true);
    fileInput.focus();
    return;
  }
  const name = nameInput.value;
  if (!/^[A-Za-z0-9._-]{1,100}$/.test(name) || name === "." || name === "..") {
    fileNotice("Choose a name with letters, numbers, periods, dashes, or underscores.", true);
    nameInput.focus();
    return;
  }
  const uploadButton = element("upload-button");
  uploadButton.disabled = fileInput.disabled = nameInput.disabled = true;
  fileNotice(`Uploading ${name}…`);
  try {
    if (singleUploadLimit !== null && file.size > singleUploadLimit) await uploadInParts(name, file);
    else await request(fileUrl(name), { method: "PUT", body: file });
    fileInput.value = "";
    fileNotice(`Uploaded ${name}.`);
  } catch (error) {
    fileNotice(error.message, true);
    return;
  } finally {
    uploadButton.disabled = fileInput.disabled = false;
    if (fileInput.files.length === 0) updateUploadName();
    else nameInput.disabled = false;
  }
  await refresh().catch(() => fileNotice("Upload complete. Refresh to update your storage usage.", true));
});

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
    notice(error.message, true);
  }
});
const pairingCode = new URLSearchParams(window.location.hash.slice(1)).get("pair")
  || sessionStorage.getItem("lintdrive-pairing");
sessionStorage.removeItem("lintdrive-pairing");
if (pairingCode && /^[A-F0-9]{4}-[A-F0-9]{4}$/.test(pairingCode)) {
  history.replaceState(null, "", window.location.pathname + window.location.search);
  codeField.value = pairingCode;
  codeField.focus();
}
refresh().catch((error) => notice(error.message, true));
