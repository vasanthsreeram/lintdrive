const pairing = new URLSearchParams(window.location.hash.slice(1)).get("pair");
if (pairing && /^[A-F0-9]{4}-[A-F0-9]{4}$/.test(pairing)) {
  sessionStorage.setItem("lintdrive-pairing", pairing);
  history.replaceState(null, "", window.location.pathname + window.location.search);
}
