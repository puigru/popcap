// Make the page cross-origin isolated on hosts that cannot send COOP/COEP
// (GitHub Pages): install sw.js, which adds the headers, then reload once so
// the page itself comes through it.  A no-op behind popcap-server.
(() => {
  const FLAG = 'popcap-coi-reload';
  document.documentElement.dataset.isolated = String(self.crossOriginIsolated);   // for diagnostics
  if (self.crossOriginIsolated) { sessionStorage.removeItem(FLAG); return; }
  if (!window.isSecureContext || !('serviceWorker' in navigator)) return;
  const reloadOnce = () => {
    if (sessionStorage.getItem(FLAG)) return;   // the worker could not help; run without isolation
    sessionStorage.setItem(FLAG, '1');
    location.reload();
  };
  navigator.serviceWorker.register('sw.js').then((reg) => {
    if (navigator.serviceWorker.controller || reg.active) reloadOnce();
    else navigator.serviceWorker.addEventListener('controllerchange', reloadOnce);
  }, (e) => console.warn('isolation service worker:', e));
})();
