const pairingPattern = /^[A-F0-9]{4}-[A-F0-9]{4}$/;
const pairing = new URLSearchParams(window.location.hash.slice(1)).get("pair");
if (pairingPattern.test(pairing ?? "")) {
  sessionStorage.setItem("lintdrive-pairing", pairing);
  history.replaceState(null, "", window.location.pathname + window.location.search);
}
document.getElementById("pairing-note").hidden =
  !pairingPattern.test(sessionStorage.getItem("lintdrive-pairing") ?? "");
