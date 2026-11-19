const element = (id) => document.getElementById(id);
const codeField = element("code");
const form = element("review-form");
const approval = element("approval");
const approveButton = element("approve");
const reviewButton = element("review-button");
let reviewedCode = "";

const messages = {
  invalid_user_code: "Enter the code in the format 0000-0000.",
  pairing_not_found: "This code has expired or was already used. Start a new connection on the device.",
  workspace_sign_in_required: "Sign in to the Lint Labs workspace and refresh this page.",
  device_not_found: "This connection is already gone.",
};

function notice(message, error = false) {
  const item = element("notice");
  item.textContent = message;
  item.dataset.error = String(error);
}

async function api(path, body) {
  const options = body === undefined ? {} : {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  };
  const response = await fetch(path, options);
  if (!response.ok) {
    const result = await response.json().catch(() => ({}));
    throw new Error(messages[result.error] || "The request failed. Try again.");
  }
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

async function refresh() {
  const result = await api("/manage/api");
  element("account").textContent = result.identity;
  element("sign-out").hidden = !result.uses_workos;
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
