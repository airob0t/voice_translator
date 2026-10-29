(() => {
  const root = document.documentElement;
  const header = document.querySelector('[data-header]');
  const themeToggle = document.querySelector('[data-theme-toggle]');
  const menuToggle = document.querySelector('[data-menu-toggle]');
  const mobileNav = document.querySelector('[data-mobile-nav]');
  const mobileMedia = window.matchMedia('(max-width: 700px)');
  const reduceMotion = window.matchMedia('(prefers-reduced-motion: reduce)');

  const updateHeader = () => {
    header?.classList.toggle('is-scrolled', window.scrollY > 12);
  };

  updateHeader();
  window.addEventListener('scroll', updateHeader, { passive: true });

  const updateThemeControl = () => {
    if (!themeToggle) return;
    const nextTheme = root.dataset.theme === 'dark' ? '浅色' : '深色';
    themeToggle.setAttribute('aria-label', `切换到${nextTheme}主题`);
    themeToggle.setAttribute('title', `切换到${nextTheme}主题`);
    const themeColor = document.querySelector('meta[name="theme-color"]');
    themeColor?.setAttribute('content', root.dataset.theme === 'dark' ? '#101613' : '#f6f8f4');
  };

  updateThemeControl();
  themeToggle?.addEventListener('click', () => {
    const theme = root.dataset.theme === 'dark' ? 'light' : 'dark';
    root.dataset.theme = theme;
    try {
      localStorage.setItem('xingyi-theme', theme);
    } catch (_) {}
    updateThemeControl();
  });

  const setMenu = (open) => {
    if (!header || !menuToggle || !mobileNav) return;
    header.classList.toggle('is-open', open);
    document.body.classList.toggle('menu-open', open);
    menuToggle.setAttribute('aria-expanded', String(open));
    menuToggle.setAttribute('aria-label', open ? '关闭导航菜单' : '打开导航菜单');
    mobileNav.inert = mobileMedia.matches && !open;
  };

  setMenu(false);
  menuToggle?.addEventListener('click', () => {
    setMenu(menuToggle.getAttribute('aria-expanded') !== 'true');
  });

  mobileNav?.querySelectorAll('a').forEach((link) => {
    link.addEventListener('click', () => setMenu(false));
  });

  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && menuToggle?.getAttribute('aria-expanded') === 'true') {
      setMenu(false);
      menuToggle.focus();
    }
  });

  mobileMedia.addEventListener('change', () => setMenu(false));

  const previewContent = {
    main: {
      src: new URL('./assets/screenshot-main.png', import.meta.url).href,
      alt: '星译实时翻译主界面，展示翻译设置与双栏流式字幕',
      title: '星译 · 实时语音翻译',
      caption: '清晰的双栏字幕，让源文与译文始终一目了然。',
    },
    glossary: {
      src: new URL('./assets/screenshot-glossary.png', import.meta.url).href,
      alt: '星译固定译名界面，展示术语添加、搜索、方向和启停管理',
      title: '星译 · 固定译名',
      caption: '让品牌名与专业术语保持统一，重要表达始终准确。',
    },
  };

  const tabs = [...document.querySelectorAll('[data-preview-tab]')];
  const previewImage = document.querySelector('[data-preview-image]');
  const previewTitle = document.querySelector('[data-preview-title]');
  const previewCaption = document.querySelector('[data-preview-caption]');
  const previewPanel = document.querySelector('#preview-panel');
  let previewTimer;

  const selectPreview = (tab, focus = false) => {
    const key = tab.dataset.previewTab;
    const content = previewContent[key];
    if (!content || !previewImage) return;

    tabs.forEach((item) => {
      const selected = item === tab;
      item.setAttribute('aria-selected', String(selected));
      item.tabIndex = selected ? 0 : -1;
    });
    previewPanel?.setAttribute('aria-labelledby', tab.id);
    if (focus) tab.focus();

    window.clearTimeout(previewTimer);
    previewImage.classList.add('is-switching');
    previewTimer = window.setTimeout(() => {
      previewImage.src = content.src;
      previewImage.alt = content.alt;
      if (previewTitle) previewTitle.textContent = content.title;
      if (previewCaption) previewCaption.textContent = content.caption;
      previewImage.classList.remove('is-switching');
    }, reduceMotion.matches ? 0 : 140);
  };

  tabs.forEach((tab, index) => {
    tab.addEventListener('click', () => selectPreview(tab));
    tab.addEventListener('keydown', (event) => {
      let nextIndex;
      if (event.key === 'ArrowRight') nextIndex = (index + 1) % tabs.length;
      if (event.key === 'ArrowLeft') nextIndex = (index - 1 + tabs.length) % tabs.length;
      if (event.key === 'Home') nextIndex = 0;
      if (event.key === 'End') nextIndex = tabs.length - 1;
      if (nextIndex !== undefined) {
        event.preventDefault();
        selectPreview(tabs[nextIndex], true);
      }
    });
  });

  const toast = document.querySelector('[data-toast]');
  let toastTimer;
  const showToast = (message) => {
    if (!toast) return;
    toast.textContent = message;
    toast.classList.add('is-visible');
    window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(() => toast.classList.remove('is-visible'), 2200);
  };

  const fallbackCopy = (text) => {
    const textarea = document.createElement('textarea');
    textarea.value = text;
    textarea.style.position = 'fixed';
    textarea.style.opacity = '0';
    document.body.appendChild(textarea);
    textarea.select();
    const copied = document.execCommand('copy');
    textarea.remove();
    return copied;
  };

  document.querySelector('[data-copy-command]')?.addEventListener('click', async () => {
    const command = 'git clone https://github.com/airob0t/voice_translator.git';
    try {
      if (navigator.clipboard && window.isSecureContext) {
        await navigator.clipboard.writeText(command);
      } else if (!fallbackCopy(command)) {
        throw new Error('Copy command failed');
      }
      showToast('克隆命令已复制');
    } catch (_) {
      showToast('复制失败，请手动选择命令');
    }
  });

  const reveals = document.querySelectorAll('.reveal');
  if ('IntersectionObserver' in window && !reduceMotion.matches) {
    const observer = new IntersectionObserver((entries) => {
      entries.forEach((entry) => {
        if (entry.isIntersecting) {
          entry.target.classList.add('revealed');
          observer.unobserve(entry.target);
        }
      });
    }, { threshold: 0.08, rootMargin: '0px 0px -30px' });
    reveals.forEach((element) => observer.observe(element));
  } else {
    reveals.forEach((element) => element.classList.add('revealed'));
  }

  const year = document.querySelector('[data-year]');
  if (year) year.textContent = String(new Date().getFullYear());
})();
