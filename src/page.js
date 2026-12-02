// Injected into every page and frame: right-click on a video/audio shows "save this".
(() => {
  if (window.__sabok) return;
  window.__sabok = true;
  const isTop = window === window.top;
  const post = (o) => {
    try {
      if (isTop) window.ipc.postMessage(JSON.stringify(o));
      else window.top.postMessage({ __sabok: o }, '*');
    } catch (_) {}
  };
  if (isTop) {
    window.addEventListener('message', (e) => {
      if (e.data && e.data.__sabok && e.data.__sabok.cmd === 'pick') post(e.data.__sabok);
    });
  }

  const inside = (el, x, y) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;
  };
  const findMedia = (e) => {
    let el = e.target && e.target.closest ? e.target.closest('video,audio') : null;
    if (!el && document.elementsFromPoint) {
      el = document.elementsFromPoint(e.clientX, e.clientY).find((x) => x.tagName === 'VIDEO' || x.tagName === 'AUDIO');
    }
    if (!el) {
      // Players often cover the <video> with overlays that hide it from hit-testing.
      el = [...document.querySelectorAll('video')].find((v) => inside(v, e.clientX, e.clientY)) || null;
    }
    return el;
  };

  let host = null;
  const hide = () => { if (host) host.style.display = 'none'; };
  const show = (x, y, el) => {
    if (!host) {
      host = document.createElement('div');
      host.style.cssText = 'position:fixed;z-index:2147483647;left:0;top:0;display:none;';
      const sr = host.attachShadow({ mode: 'closed' });
      sr.innerHTML = `<style>
        .m{background:#1f222a;border:1px solid #3a3f4b;border-radius:10px;padding:4px;box-shadow:0 8px 24px #0008;
           font:13px "Segoe UI",Tahoma,sans-serif;color:#e8e8ea;direction:rtl;min-width:200px}
        .i{padding:8px 12px;border-radius:7px;cursor:pointer;white-space:nowrap}
        .i:hover{background:#4f8cff;color:#fff}
        .s{color:#9aa0ab;font-size:11px;padding:4px 12px 2px}
      </style>
      <div class="m"><div class="i" data-a="pick">⬇ ذخیره همین ویدیو</div><div class="s">Sabok</div></div>`;
      sr.addEventListener('click', (ev) => {
        const a = ev.target.closest('[data-a]');
        if (a && host._payload) post(host._payload);
        hide();
      });
    }
    if (!host.isConnected) (document.body || document.documentElement).appendChild(host);
    host._payload = {
      cmd: 'pick',
      src: el.currentSrc || el.src || '',
      tag: el.tagName.toLowerCase(),
      page: location.href,
      title: (window.top === window ? document.title : '') || '',
    };
    host.style.display = 'block';
    host.style.left = Math.max(0, Math.min(x, innerWidth - 220)) + 'px';
    host.style.top = Math.max(0, Math.min(y, innerHeight - 60)) + 'px';
  };

  window.addEventListener('contextmenu', (e) => {
    if (host && e.composedPath().includes(host)) return;
    const el = findMedia(e);
    if (!el) { hide(); return; }
    e.preventDefault();
    e.stopImmediatePropagation();
    show(e.clientX, e.clientY, el);
  }, true);
  window.addEventListener('mousedown', (e) => { if (host && !e.composedPath().includes(host)) hide(); }, true);
  window.addEventListener('scroll', hide, true);
  window.addEventListener('blur', hide);
  window.addEventListener('keydown', (e) => { if (e.key === 'Escape') hide(); }, true);

  // Browser shortcuts while the page has focus.
  if (isTop) {
    window.addEventListener('keydown', (e) => {
      if (!e.ctrlKey || e.altKey) return;
      const k = e.key.toLowerCase();
      const m = k === 't' ? 't' : k === 'w' ? 'w' : k === 'l' ? 'l' : k === 'tab' ? (e.shiftKey ? 'prev' : 'next') : null;
      if (!m) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      post({ cmd: 'key', k: m });
    }, true);
  }
})();
