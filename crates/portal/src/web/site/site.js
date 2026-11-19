const dialog = document.querySelector('#film-dialog');
const film = document.querySelector('#film');
const opener = document.querySelector('[data-film]');

if (opener && typeof dialog.showModal === 'function') {
  opener.hidden = false;
  opener.addEventListener('click', () => {
    dialog.showModal();
    film.play().catch(() => {});
  });
  dialog.querySelector('.close').addEventListener('click', () => dialog.close());
  dialog.addEventListener('click', event => {
    if (event.target === dialog) dialog.close();
  });
  dialog.addEventListener('close', () => {
    film.pause();
    opener.focus();
  });
}
