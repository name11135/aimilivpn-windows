import init from './aimili_web.js';

init().catch(() => {
  document.querySelector('#startup p').textContent = '管理页面加载失败，请刷新后重试。';
});
