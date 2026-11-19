const handoff = document.querySelector('#handoff');
const replay = document.querySelector('#replay');
const replayLabel = replay.querySelector('span');
const caption = document.querySelector('#handoff-caption');
const status = document.querySelector('#handoff-status');
const steps = [...handoff.querySelectorAll('[data-stage]')];
const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');
const transfer = [
  { step: 'upload', message: 'Brief uploaded in the browser' },
  { step: 'approve', message: 'Second computer approved' },
  { step: 'download', message: 'Brief downloaded to the terminal' },
];
let currentStep = -1;
let timer;
let visitorPlayed = false;

function updateReplayLabel() {
  if (currentStep < 0) replayLabel.textContent = 'Play transfer';
  else if (reducedMotion.matches && currentStep < transfer.length - 1) replayLabel.textContent = 'Next step';
  else replayLabel.textContent = 'Replay transfer';
}

function showStep(index, announce) {
  currentStep = index;
  const { step, message } = transfer[index];
  handoff.dataset.step = step;
  caption.textContent = message;
  steps.forEach(item => {
    if (item.dataset.stage === step) item.setAttribute('aria-current', 'step');
    else item.removeAttribute('aria-current');
  });
  if (announce) status.textContent = message;
  updateReplayLabel();
}

function playTransfer(announce) {
  clearTimeout(timer);
  status.textContent = '';
  if (reducedMotion.matches) {
    showStep((currentStep + 1) % transfer.length, announce);
    return;
  }

  function advance(index) {
    showStep(index, announce);
    if (index < transfer.length - 1) timer = setTimeout(() => advance(index + 1), 1250);
  }
  advance(0);
}

replay.hidden = false;
replay.addEventListener('click', () => {
  visitorPlayed = true;
  playTransfer(true);
});

if ('IntersectionObserver' in window && !reducedMotion.matches) {
  const visibleFraction = .55;
  const observer = new IntersectionObserver(([entry]) => {
    if (entry.intersectionRatio < visibleFraction) return;
    observer.disconnect();
    if (!visitorPlayed && !reducedMotion.matches) playTransfer(false);
  }, { threshold: visibleFraction });
  observer.observe(handoff);
}

reducedMotion.addEventListener('change', () => {
  clearTimeout(timer);
  updateReplayLabel();
});

const dialog = document.querySelector('#film-dialog');
const film = document.querySelector('#film');
const close = dialog.querySelector('.close');
let filmTrigger;

if (typeof dialog.showModal === 'function') {
  document.querySelectorAll('[data-film]').forEach(link => {
    link.addEventListener('click', event => {
      if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      event.preventDefault();
      filmTrigger = link;
      dialog.showModal();
      document.body.classList.add('modal-open');
      close.focus();
      film.play().catch(() => {});
    });
  });

  close.addEventListener('click', () => dialog.close());

  let pressedBackdrop = false;
  dialog.addEventListener('pointerdown', event => { pressedBackdrop = event.target === dialog; });
  dialog.addEventListener('click', event => {
    if (!pressedBackdrop || event.target !== dialog) return;
    const bounds = dialog.getBoundingClientRect();
    if (event.clientX < bounds.left || event.clientX > bounds.right ||
        event.clientY < bounds.top || event.clientY > bounds.bottom) dialog.close();
  });

  dialog.addEventListener('close', () => {
    film.pause();
    document.body.classList.remove('modal-open');
    filmTrigger?.focus({ preventScroll: true });
  });
}

const size = document.querySelector('#file-size');
const sizeValue = document.querySelector('#size-value');
const count = document.querySelector('#file-count');

function updateEstimate() {
  const mb = Number(size.value);
  sizeValue.textContent = `${mb} MB`;
  count.value = Math.floor(20000 / mb).toLocaleString('en-US');
  size.setAttribute('aria-valuetext', `${mb} megabytes`);
}

size.addEventListener('input', updateEstimate);
updateEstimate();
document.querySelector('#capacity').hidden = false;
