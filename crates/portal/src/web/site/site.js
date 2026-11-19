const byId = id => document.getElementById(id);
const dialog = byId('film-dialog');
const film = byId('film');
const filmLink = document.querySelector('[data-film]');
if (typeof dialog.showModal === 'function') {
  filmLink.addEventListener('click', event => {
    event.preventDefault();
    dialog.showModal();
    document.body.classList.add('modal-open');
    dialog.querySelector('.close').focus();
    film.play().catch(() => {});
  });
  dialog.querySelector('.close').addEventListener('click', () => dialog.close());
  dialog.addEventListener('click', event => { if (event.target === dialog && (event.offsetX < 0 || event.offsetX >= dialog.clientWidth || event.offsetY < 0 || event.offsetY >= dialog.clientHeight)) dialog.close(); });
  dialog.addEventListener('close', () => {
    film.pause();
    document.body.classList.remove('modal-open');
    filmLink.focus({preventScroll:true});
  });
}

function animatePanel(panel) {
  panel.classList.remove('active-enter');
  void panel.offsetWidth;
  panel.classList.add('active-enter');
}

function bindTabs(tabList, change) {
  const tabs = [...tabList.querySelectorAll('[role=tab]')];
  function select(tab) {
    tabs.forEach(item => {
      const selected = item === tab;
      item.setAttribute('aria-selected', String(selected));
      item.tabIndex = selected ? 0 : -1;
    });
    change(tab);
  }
  tabs.forEach((tab, index) => {
    tab.addEventListener('click', () => select(tab));
    tab.addEventListener('keydown', event => {
      const vertical = tabList.getAttribute('aria-orientation') === 'vertical';
      const previous = vertical ? 'ArrowUp' : 'ArrowLeft';
      const next = vertical ? 'ArrowDown' : 'ArrowRight';
      const target = { [previous]: tabs[(index + tabs.length - 1) % tabs.length], [next]: tabs[(index + 1) % tabs.length], Home:tabs[0], End:tabs[tabs.length - 1] }[event.key];
      if (target) { event.preventDefault(); select(target); target.focus(); }
    });
  });
}

const workspaceMenu = document.querySelector('.work-menu');
const horizontal = window.matchMedia('(max-width: 720px)');
function orientMenu() { workspaceMenu.setAttribute('aria-orientation', horizontal.matches ? 'horizontal' : 'vertical'); }
orientMenu();
horizontal.addEventListener('change', orientMenu);
bindTabs(workspaceMenu, tab => {
  const current = byId(tab.getAttribute('aria-controls'));
  document.querySelectorAll('.work-panel').forEach(panel => { panel.hidden = panel !== current; });
  animatePanel(current);
});

const fileSize = byId('file-size');
function estimate() {
  const mb = Number(fileSize.value);
  byId('size-value').textContent = mb+' MB';
  byId('file-count').textContent = Math.floor(20000/mb).toLocaleString('en-US');
  fileSize.setAttribute('aria-valuetext',mb+' megabytes');
}
fileSize.addEventListener('input',estimate);
estimate();

const pointerEffects = matchMedia('(hover:hover) and (pointer:fine) and (prefers-reduced-motion:no-preference)');
const hero = document.querySelector('.hero');
hero.addEventListener('pointermove', event => {
  if (!pointerEffects.matches) return;
  const box = hero.getBoundingClientRect();
  hero.style.setProperty('--move-x', ((event.clientX-box.left)/box.width-.5)*12+'px');
  hero.style.setProperty('--move-y', ((event.clientY-box.top)/box.height-.5)*9+'px');
});
hero.addEventListener('pointerleave', () => { hero.style.removeProperty('--move-x'); hero.style.removeProperty('--move-y'); });
if ('IntersectionObserver' in window) {
  const observer = new IntersectionObserver(entries => {
    entries.filter(item => item.isIntersecting).forEach(item => { item.target.classList.add('is-arriving'); observer.unobserve(item.target); });
  },{threshold:.12});
  document.querySelectorAll('.section').forEach(section => observer.observe(section));
}

document.querySelector('.copy').addEventListener('click', async event => {
  const button = event.currentTarget;
  const state = document.querySelector('.copy-state');
  try { await navigator.clipboard.writeText(button.dataset.command); state.textContent = 'Copied'; }
  catch { const range = document.createRange(); range.selectNodeContents(byId('pair-command')); const selection = getSelection(); selection.removeAllRanges(); selection.addRange(range); state.textContent = 'Command selected. Use Copy to finish.'; }
});
