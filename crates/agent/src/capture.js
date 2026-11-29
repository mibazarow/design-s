(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const px = (v) => { const n = parseFloat(v); return Number.isFinite(n) ? n : 0; };
  const num = (v) => { const n = parseFloat(v); return Number.isFinite(n) ? n : null; };
  const family = (v) => (v || '').split(',')[0].trim().replace(/^["']|["']$/g, '');
  const transparent = (c) => !c || c === 'transparent' || /rgba?\(\s*0\s*,\s*0\s*,\s*0\s*,\s*0(?:\.0+)?\s*\)/.test(c);
  const frozen = document.createElement('style');
  frozen.textContent = '*,*::before,*::after{animation:none!important;transition:none!important;caret-color:transparent!important}';
  document.head.appendChild(frozen);
  await document.fonts.ready;
  const heightOf = () => Math.max(document.documentElement.scrollHeight, document.body ? document.body.scrollHeight : 0);
  for (let y = 0; y < heightOf(); y += Math.max(480, innerHeight * 0.8)) {
    scrollTo(0, y);
    await sleep(90);
  }
  scrollTo(0, 0);
  await sleep(160);
  await Promise.all([...document.images].map((img) => img.complete ? Promise.resolve() : new Promise((resolve) => {
    img.addEventListener('load', resolve, { once: true });
    img.addEventListener('error', resolve, { once: true });
    setTimeout(resolve, 2500);
  })));

  const nodes = [];
  let sequence = 0;
  let left = 1600;
  const docX = (r) => r.left + scrollX;
  const docY = (r) => r.top + scrollY;
  const styleOf = (el, pseudo) => getComputedStyle(el, pseudo || null);
  const skipTags = new Set(['script', 'style', 'link', 'meta', 'head', 'noscript', 'template', 'title']);
  const hardTags = new Set(['img', 'svg', 'canvas', 'iframe', 'video', 'audio', 'input', 'select', 'textarea', 'math', 'object', 'embed', 'picture']);
  const visible = (el) => {
    const cs = styleOf(el);
    if (cs.display === 'none' || cs.visibility === 'hidden' || Number(cs.opacity) === 0) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0.5 && r.height > 0.5;
  };
  const label = (el, tag) => {
    const cls = typeof el.className === 'string' ? el.className.trim().split(/\s+/).slice(0, 2).join('.') : '';
    return (el.id ? '#' + el.id : '') + (cls ? '.' + cls : '') || tag;
  };

  const walk = (el) => {
    if (left-- <= 0 || !(el instanceof Element)) return;
    const tag = el.tagName.toLowerCase();
    if (skipTags.has(tag)) return;
    try {
      if (!visible(el)) return;
    } catch {
      return;
    }
    const r = el.getBoundingClientRect();
    const x = docX(r), y = docY(r), w = r.width, h = r.height;
    if (x + w < 0 || y + h < 0) return;
    const cs = styleOf(el);
    const id = String(++sequence);
    el.setAttribute('data-ds-copy', id);
    const base = { id, tag, name: label(el, tag), x, y, w, h };
    const pseudo = ['::before', '::after'].some((p) => {
      const c = styleOf(el, p).content;
      return c && c !== 'none' && c !== 'normal';
    });
    const transformed = cs.transform !== 'none';
    const filtered = cs.filter !== 'none' || cs.mixBlendMode !== 'normal' || cs.clipPath !== 'none';
    if (hardTags.has(tag) || transformed || filtered || pseudo) {
      nodes.push({ ...base, kind: 'hard', crop: true });
      return;
    }
    const bg = cs.backgroundColor;
    const bgImage = cs.backgroundImage;
    const borderWidth = px(cs.borderTopWidth);
    const borderColor = cs.borderTopColor;
    const radius = px(cs.borderTopLeftRadius);
    const opacity = Number(cs.opacity);
    const hasBg = !transparent(bg);
    const hasImage = bgImage && bgImage !== 'none';
    const hasBorder = borderWidth > 0.2 && !transparent(borderColor);
    if (hasImage) {
      nodes.push({ ...base, kind: 'background', crop: true, isolate: true, fill: hasBg ? bg : null, border: hasBorder ? { color: borderColor, width: borderWidth } : null, radius, opacity });
    } else if (hasBg || hasBorder) {
      nodes.push({ ...base, kind: 'shape', fill: hasBg ? bg : null, border: hasBorder ? { color: borderColor, width: borderWidth } : null, radius, opacity });
    }
    for (const child of el.childNodes) {
      if (child.nodeType !== 3) continue;
      const text = child.textContent.replace(/\s+/g, ' ').trim();
      if (!text) continue;
      const range = document.createRange();
      range.selectNodeContents(child);
      const tr = range.getBoundingClientRect();
      if (tr.width < 0.5 || tr.height < 0.5) continue;
      const tc = cs.textTransform;
      nodes.push({
        kind: 'text',
        tag: '#text',
        name: text.slice(0, 48),
        x: docX(tr),
        y: docY(tr),
        w: tr.width,
        h: tr.height,
        text: tc === 'uppercase' ? text.toUpperCase() : tc === 'lowercase' ? text.toLowerCase() : text,
        font: {
          family: family(cs.fontFamily),
          size: px(cs.fontSize),
          weight: parseInt(cs.fontWeight, 10) || 400,
          italic: cs.fontStyle.includes('italic'),
          lineHeight: cs.lineHeight === 'normal' ? null : px(cs.lineHeight),
          letterSpacing: num(cs.letterSpacing),
          align: cs.textAlign,
          underline: String(cs.textDecorationLine).includes('underline'),
        },
        color: cs.color,
        opacity,
      });
    }
    for (const child of el.children) walk(child);
  };

  walk(document.body);
  return {
    url: location.href,
    title: document.title,
    width: Math.max(document.documentElement.scrollWidth, innerWidth),
    height: Math.min(Math.max(heightOf(), innerHeight), 16000),
    background: styleOf(document.body).backgroundColor,
    nodes,
    truncated: left <= 0,
  };
})()
