// Verify the existing siboot page with mocked events and local request interception.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright');

const source = path.resolve(__dirname, '../bootstrap/src/web.html');
const output = path.resolve(process.argv[2] || 'build/siboot-ui');
const report = {
  startedAt: new Date().toISOString(), nodePid: process.pid, listeningPort: null,
  stopMethod: 'browser.close() in finally, with a 45-second browser timeout',
  passed: false, browserClosed: false, scenarios: [],
};
const markup = fs.readFileSync(source, 'utf8');

async function emit(page, event) {
  await page.evaluate(value => {
    window.fixtureStream.onmessage({ data: JSON.stringify({ at: Date.now(), ...value }) });
  }, event);
}

async function answer(page, action, expected) {
  const request = page.waitForRequest(value => value.url().endsWith('/answer'));
  await action();
  assert.deepEqual((await request).postDataJSON(), expected);
  await emit(page, { t: 'answered', id: expected.id });
}

async function checkPage(browser, name, viewport) {
  const page = await browser.newPage({ viewport });
  const errors = [], actions = [];
  let rejectAnswer = false;
  page.on('pageerror', error => errors.push(error.message));
  await page.addInitScript(() => {
    window.helperShares = [];
    window.shareMode = 'ok';
    Object.defineProperty(navigator, 'canShare', { value: value => window.shareMode !== 'unsupported' && value.files?.length === 1 });
    Object.defineProperty(navigator, 'share', { value: value => {
      if (!navigator.userActivation.isActive) throw new Error('File share requires the original click');
      if (window.shareMode === 'cancel') return Promise.reject(new DOMException('Cancelled', 'AbortError'));
      if (window.shareMode === 'fail') return Promise.reject(new Error('Share rejected'));
      const file = value.files[0];
      const finished = window.shareMode === 'pending' ? new Promise(resolve => window.finishShare = resolve) : Promise.resolve();
      return finished.then(() => file.text()).then(data => window.helperShares.push({ name: file.name, data }));
    } });
    window.EventSource = class {
      constructor(url) { this.url = url; this.closed = false; window.fixtureStream = this; }
      addEventListener() {}
      close() { this.closed = true; }
    };
  });
  await page.route('https://siboot.test/**', async route => {
    const request = route.request(), url = new URL(request.url());
    if (url.pathname.endsWith('/NetworkAssistant.shortcut')) {
      actions.push({ path: url.pathname, method: request.method() });
      return route.fulfill({ contentType: 'application/octet-stream', body: 'AEA1signed-shortcut-fixture' });
    }
    if (url.pathname.endsWith('/check-launch')) {
      actions.push({ path: url.pathname, method: request.method() });
      return route.fulfill({ status: 204 });
    }
    if (url.pathname.endsWith('/answer') || url.pathname.endsWith('/stop') || url.pathname.endsWith('/switch-account')) {
      actions.push({ path: url.pathname, fields: request.postDataJSON() });
      if (url.pathname.endsWith('/answer') && rejectAnswer) return route.abort();
      return route.fulfill({ contentType: 'application/json', body: '{}' });
    }
    return route.fulfill({ contentType: 'text/html; charset=utf-8', body: markup });
  });
  try {
    await page.goto('https://siboot.test/run/');
    assert.equal(await page.locator('html').getAttribute('lang'), 'zh-CN');
    await page.getByRole('heading', { name: '正在连接 siboot…' }).waitFor();
    await emit(page, { t: 'header', version: '0.22.1-triple.12', tagline: '安装三合一', note: '请保持 Open Minis 打开。' });
    assert.equal(await page.getByRole('button', { name: '切换账号', exact: true }).count(), 0);
    await emit(page, { t: 'account_switch', available: true, requested: false });
    assert.equal(await page.locator('#ask').isVisible(), false, 'a saved account does not add a mandatory question');
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    const switchRequest = page.waitForRequest(value => value.url().endsWith('/switch-account'));
    await page.getByRole('button', { name: '切换账号', exact: true }).click();
    assert.deepEqual((await switchRequest).postDataJSON(), {});
    await page.getByRole('button', { name: '已选切换', exact: true }).waitFor();
    assert.equal(await page.getByRole('button', { name: '已选切换', exact: true }).isDisabled(), true);
    await page.screenshot({ path: path.join(output, name + '-account-switch.png'), fullPage: true });
    await emit(page, { t: 'account_switch', available: false, requested: true });
    assert.equal(await page.locator('#switch-account').isVisible(), false);
    await emit(page, { t: 'plan', steps: ['检查网络与安装包', '配对这台设备', '连接设备', '签名', '安装'] });
    await emit(page, { t: 'step', n: 1, title: '正在下载完整更新包' });
    await emit(page, { t: 'progress', label: '下载', bytes: true, done: 10 * 1048576, total: 20 * 1048576 });
    assert.match(await page.locator('.progress-text').first().textContent(), /10\.0 \/ 20\.0 MB/);
    assert.equal(await page.getByRole('progressbar').first().getAttribute('aria-valuenow'), '50');
    await page.getByRole('checkbox', { name: '显示详细信息' }).check();
    assert.equal(await page.locator('body').getAttribute('class'), 'details');

    await emit(page, { t: 'ask', id: 1, kind: 'text', question: '登录 Apple 账户', label: '邮箱', placeholder: 'name@example.com' });
    const email = page.getByPlaceholder('name@example.com');
    assert.equal(await email.getAttribute('type'), 'email');
    assert.equal(await email.getAttribute('autocomplete'), 'username');
    await email.fill('fixture@example.com');
    await answer(page, () => page.getByRole('button', { name: '继续', exact: true }).click(), { id: 1, value: 'fixture@example.com' });

    await emit(page, { t: 'ask', id: 2, kind: 'secret', question: '输入密码', label: '密码' });
    const secret = page.locator('#ask input');
    assert.equal(await secret.getAttribute('type'), 'password');
    assert.equal(await secret.getAttribute('autocomplete'), 'current-password');
    await secret.fill('fixture-only-password');
    await answer(page, () => page.getByRole('button', { name: '继续', exact: true }).click(), { id: 2, value: 'fixture-only-password' });

    await emit(page, { t: 'ask', id: 3, kind: 'code', question: '输入验证码', more: true, hints: [] });
    await answer(page, () => page.getByRole('button', { name: '其他验证方式', exact: true }).click(), { id: 3, more: true });
    await emit(page, { t: 'ask', id: 4, kind: 'code', question: '输入验证码', hints: [] });
    assert.equal(await page.getByLabel('验证码', { exact: true }).getAttribute('autocomplete'), 'one-time-code');
    await answer(page, () => page.getByLabel('验证码', { exact: true }).fill('12a3456'), { id: 4, value: '123456' });

    await emit(page, { t: 'ask', id: 5, kind: 'confirm', question: '继续安装？', default: true });
    await answer(page, () => page.getByRole('button', { name: '是', exact: true }).click(), { id: 5, yes: true });
    await emit(page, { t: 'ask', id: 6, kind: 'confirm', question: '保存日志？', default: false });
    await answer(page, () => page.getByRole('button', { name: '否', exact: true }).click(), { id: 6, yes: false });

    await emit(page, { t: 'ask', id: 7, kind: 'choose', question: '选择团队', options: ['第一个团队', '第二个团队'] });
    assert.equal(await page.getByRole('button', { name: '返回', exact: true }).count(), 0);
    assert.equal(await page.locator('#ask .actions').count(), 0);
    await answer(page, () => page.getByRole('button', { name: '第二个团队', exact: true }).click(), { id: 7, index: 1 });
    await emit(page, { t: 'ask', id: 70, kind: 'choose', question: '移除已保存的账户', options: ['账户一', '账户二'], canGoBack: true });
    await answer(page, () => page.getByRole('button', { name: '返回', exact: true }).click(), { id: 70, cancel: true });
    await emit(page, { t: 'ask', id: 8, kind: 'line', question: '可选备注', label: '备注' });
    await answer(page, () => page.getByRole('button', { name: '取消', exact: true }).click(), { id: 8, cancel: true });
    await emit(page, { t: 'ask', id: 9, kind: 'line', question: '可选备注', label: '备注' });
    await answer(page, () => page.getByRole('button', { name: '继续', exact: true }).click(), { id: 9, value: '' });

    await emit(page, { t: 'done', summary: '完整更新包校验完成' });
    await emit(page, { t: 'step', n: 2, title: '准备配对这台设备' });
    await emit(page, {
      t: 'ask', id: 10, kind: 'ready', question: '开始配对',
      steps: ['打开「设置」。', '进入「隐私与安全性 → 开发者模式」。', '选择「与 siboot 配对」。'],
      notes: ['配对完成后返回 Open Minis。'],
    });
    await page.getByRole('button', { name: '开始', exact: true }).waitFor();
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    await page.screenshot({ path: path.join(output, 'siboot-' + name + '-running.png'), fullPage: true });
    await answer(page, () => page.getByRole('button', { name: '开始', exact: true }).click(), { id: 10, go: true });
    await emit(page, { t: 'pin', code: '012345', note: '在系统设置中输入验证码。' });
    assert.equal(await page.locator('.pin-digit').count(), 6);
    await page.getByRole('heading', { name: '验证码', exact: true }).waitFor();
    await emit(page, { t: 'pin_end' });

    await emit(page, { t: 'done', summary: '配对完成' });
    await emit(page, { t: 'step', n: 3, title: '连接设备' });
    await emit(page, { t: 'status', text: '正在自动恢复本机连接，请稍候' });
    assert.equal(await page.locator('.guide').count(), 0);
    await page.getByText('正在自动恢复本机连接，请稍候', { exact: true }).waitFor();
    await page.screenshot({ path: path.join(output, 'siboot-' + name + '-automatic.png'), fullPage: true });
    await emit(page, { t: 'status', text: '正在其他端口查找本机配对服务' });
    assert.equal(await page.locator('.guide').count(), 0);
    assert.equal(await page.getByRole('button', { name: '尝试蜂窝数据模式', exact: true }).count(), 0);
    assert(!/下面的步骤|下方提示/.test(await page.locator('body').textContent()));
    await emit(page, { t: 'status', text: '正在检测网络助手' });
    const helperURL = 'shortcuts://x-callback-url/run-shortcut?name=example&input=text';
    const activeCheckURL = 'https://siboot.test/check-launch';
    const localFile = { index: 1, url: 'helper/install-1/NetworkAssistant.shortcut', filename: '三合一网络助手.shortcut' };
    await emit(page, {
      t: 'ask', id: 100, kind: 'choose', question: '三合一网络助手', automatic: true,
      options: ['打开快捷指令', '安装快捷指令', '手动连接'], file: localFile,
    });
    await emit(page, { t: 'handoff', id: 'automatic-check', label: '打开网络助手', url: activeCheckURL });
    assert.equal(await page.locator('#ask button').count(), 3, 'All choices must be available during the automatic check');
    assert.equal(await page.getByRole('link', { name: '打开网络助手' }).count(), 0, 'Checking must reuse the existing Open button');
    assert.equal(await page.locator('.step[data-state=active] .line').textContent(), '正在检测网络助手');
    await page.screenshot({ path: path.join(output, 'siboot-' + name + '-helper-check.png'), fullPage: true });
    const install = page.getByRole('button', { name: '安装快捷指令', exact: true });
    assert.equal(await page.locator('#ask .ready-note').isHidden(), true,
      'Preparing a helper file must not add explanatory text');
    await page.waitForFunction(() => [...document.querySelectorAll('#ask button')].some(b => b.textContent === '安装快捷指令' && !b.disabled));
    assert.equal(await page.locator('#ask .ready-note').isHidden(), true,
      'A ready install button must not show a persistent explanation');
    const prefetched = actions.filter(action => action.path.endsWith('/NetworkAssistant.shortcut')).length;
    const previousAnswers = actions.filter(action => action.path.endsWith('/answer')).length;
    for (let attempt = 0; attempt < 2; attempt++) {
      const launch = page.waitForRequest(value => value.url() === activeCheckURL);
      await page.getByRole('button', { name: '打开快捷指令', exact: true }).click();
      await launch;
    }
    assert.equal(actions.filter(action => action.path.endsWith('/answer')).length, previousAnswers,
      'Opening an active check must reuse its callback instead of starting another request');
    await emit(page, { t: 'handoff_end', id: 'stale-check' });
    const initialTime = await page.locator('.step[data-state=active] .time').textContent();
    await page.waitForFunction(before => document.querySelector('.step[data-state=active] .time').textContent !== before, initialTime);
    assert.equal(actions.filter(action => action.path.endsWith('/answer')).length, previousAnswers,
      'The choices stay responsive while elapsed time advances and checking runs');
    await page.evaluate(() => window.shareMode = 'cancel');
    await install.click();
    await page.getByText('已取消分享，可重试或选择手动连接。', { exact: true }).waitFor();
    assert.equal(actions.filter(action => action.path.endsWith('/answer')).length, previousAnswers);
    await page.evaluate(() => window.shareMode = 'fail');
    await install.click();
    await page.getByText('分享失败，请重试或选择手动连接。', { exact: true }).waitFor();
    assert.equal(actions.filter(action => action.path.endsWith('/answer')).length, previousAnswers);
    await page.evaluate(() => window.shareMode = 'pending');
    await answer(page, async () => {
      await install.click();
      await emit(page, { t: 'choice_update', id: 100, ready: true });
      assert.equal(actions.filter(action => action.path.endsWith('/answer')).length, previousAnswers,
        'A verified helper cannot advance while the user is sharing its installation');
      assert.equal(await page.locator('#ask').isVisible(), true);
      await page.evaluate(() => window.finishShare());
    }, { id: 100, index: 1 });
    await emit(page, { t: 'handoff_end', id: 'automatic-check' });
    await page.evaluate(() => window.shareMode = 'ok');
    assert.equal(actions.filter(action => action.path.endsWith('/NetworkAssistant.shortcut')).length, prefetched,
      'The install click must share the already loaded file without another request');
    assert.deepEqual(await page.evaluate(() => window.helperShares[0]),
      { name: '三合一网络助手.shortcut', data: 'AEA1signed-shortcut-fixture' });
    assert.equal(await page.getByRole('button', { name: '导出快捷指令', exact: true }).count(), 0);
    await emit(page, {
      t: 'ask', id: 10, kind: 'choose', question: '三合一网络助手', automatic: true,
      options: ['打开快捷指令', '安装快捷指令', '手动连接'], file: localFile,
    });
    await page.getByRole('button', { name: '安装快捷指令', exact: true }).waitFor();
    assert.equal(await page.getByRole('button', { name: '返回', exact: true }).count(), 0);
    assert.equal(await page.locator('#ask .actions').count(), 0);
    assert.equal(await page.getByRole('link', { name: '打开网络助手' }).count(), 0);
    await page.screenshot({ path: path.join(output, 'siboot-' + name + '-helper-start.png'), fullPage: true });
    await answer(page, () => page.getByRole('button', { name: '打开快捷指令', exact: true }).click(), { id: 10, index: 0 });
    await emit(page, { t: 'handoff', id: 'check-1', label: '打开网络助手', url: helperURL });
    assert.equal(await page.getByRole('link', { name: '打开网络助手' }).getAttribute('href'), helperURL);
    await emit(page, { t: 'handoff_end', id: 'stale-id' });
    assert.equal(await page.getByRole('link', { name: '打开网络助手' }).count(), 1);
    await emit(page, { t: 'handoff_end', id: 'check-1' });
    assert.equal(await page.getByRole('link', { name: '打开网络助手' }).count(), 0);
    await emit(page, {
      t: 'ask', id: 11, kind: 'choose', question: '三合一网络助手', automatic: true,
      options: ['打开快捷指令', '安装快捷指令', '手动连接'], file: localFile,
    });
    await emit(page, { t: 'choice_update', id: 11, title: '未收到网络助手响应', ready: false });
    assert.equal(await page.locator('.guide').count(), 0);
    await page.screenshot({ path: path.join(output, 'siboot-' + name + '-helper-choice.png'), fullPage: true });
    await answer(page, () => page.getByRole('button', { name: '安装快捷指令', exact: true }).click(), { id: 11, index: 1 });
    await page.waitForFunction(() => window.helperShares.length === 2);
    assert.deepEqual(await page.evaluate(() => window.helperShares[1]),
      { name: '三合一网络助手.shortcut', data: 'AEA1signed-shortcut-fixture' });
    await emit(page, {
      t: 'ask', id: 12, kind: 'ready', question: '添加网络助手',
      steps: ['在分享面板中用“快捷指令”打开，或保存到“文件”后打开。', '点“添加”或替换同名指令，然后返回 Open Minis。'],
      notes: [], button: '已添加，继续',
    });
    await page.screenshot({ path: path.join(output, 'siboot-' + name + '-helper-add.png'), fullPage: true });
    await answer(page, () => page.getByRole('button', { name: '已添加，继续', exact: true }).click(), { id: 12, go: true });
    assert.equal(await page.getByRole('button', { name: '导出快捷指令' }).count(), 0);
    await emit(page, { t: 'status', text: '正在检测网络助手' });
    await emit(page, { t: 'ok', text: '网络助手已就绪' });
    assert.equal(await page.locator('.guide').count(), 0);
    await page.getByText('网络助手已就绪', { exact: true }).waitFor();
    await emit(page, {
      t: 'ask', id: 13, kind: 'choose', question: '三合一网络助手', automatic: true,
      options: ['打开快捷指令', '安装快捷指令', '手动连接'], file: localFile,
    });
    await emit(page, { t: 'choice_update', id: 11, ready: true });
    assert.equal(await page.locator('#ask').getAttribute('aria-busy'), null, 'Stale checks cannot answer a new choice');
    await answer(page, () => emit(page, { t: 'choice_update', id: 13, ready: true }), { id: 13, automatic: true });
    await emit(page, {
      t: 'ask', id: 130, kind: 'choose', question: '三合一网络助手', automatic: true,
      options: ['打开快捷指令', '安装快捷指令', '手动连接'], file: localFile,
    });
    rejectAnswer = true;
    await emit(page, { t: 'choice_update', id: 130, ready: true });
    await page.getByText('无法连接 siboot。请确认 Open Minis 仍处于打开状态，安装器在其终端中运行。', { exact: true }).waitFor();
    rejectAnswer = false;
    await answer(page, () => page.evaluate(() => window.fixtureStream.onopen()), { id: 130, automatic: true });
    await emit(page, {
      t: 'ask', id: 14, kind: 'choose', question: '三合一网络助手', automatic: true,
      options: ['打开快捷指令', '安装快捷指令', '手动连接'], file: { ...localFile, url: '' },
    });
    assert.equal(await install.isDisabled(), true);
    await page.getByText('安装包内的网络助手不可用，请重新准备完整安装包或选择手动连接。', { exact: true }).waitFor();
    await answer(page, () => page.getByRole('button', { name: '手动连接', exact: true }).click(), { id: 14, index: 2 });
    await page.evaluate(() => window.shareMode = 'unsupported');
    await emit(page, {
      t: 'ask', id: 15, kind: 'choose', question: '三合一网络助手', automatic: true,
      options: ['打开快捷指令', '安装快捷指令', '手动连接'], file: localFile,
    });
    await page.getByText('当前 Open Minis 不支持文件分享，请选择手动连接。', { exact: true }).waitFor();
    assert.equal(await install.isDisabled(), true);
    await answer(page, () => page.getByRole('button', { name: '手动连接', exact: true }).click(), { id: 15, index: 2 });
    await page.evaluate(() => window.shareMode = 'ok');
    await emit(page, {
      t: 'guide', title: '恢复本机配对连接',
      steps: ['开启飞行模式，关闭 Wi-Fi，连接 LocalDevVPN。', '返回 Open Minis，等提示后关闭飞行模式。'],
      notes: ['连接成功后自动继续。'],
    });
    await emit(page, { t: 'status', text: '连接尚未恢复，请按下方提示操作' });
    assert.equal(await page.locator('.guide').count(), 1);
    assert.equal(await page.getByRole('button', { name: '尝试蜂窝数据模式', exact: true }).count(), 0);
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    await page.screenshot({ path: path.join(output, 'siboot-' + name + '-cellular-help.png'), fullPage: true });
    await emit(page, { t: 'status', text: '正在其他端口查找本机配对服务' });
    assert.equal(await page.locator('.guide').count(), 1, 'Keep the instructions during rediscovery');
    await emit(page, { t: 'guide_end' });
    assert.equal(await page.locator('.guide').count(), 0);
    await emit(page, { t: 'done', summary: '本机配对服务已可连接' });
    await emit(page, { t: 'step', n: 4, title: '登录 Apple 账户' });
    await page.screenshot({ path: path.join(output, 'siboot-' + name + '-recovered.png'), fullPage: true });
    await emit(page, { t: 'status', text: '正在自动恢复互联网连接，请稍候' });
    await emit(page, {
      t: 'guide', title: '请恢复互联网连接',
      steps: ['从屏幕右上角向下滑动，打开控制中心。',
        '如已开启飞行模式，请关闭。确认蜂窝数据或 Wi-Fi 可以联网，并保持 LocalDevVPN 连接。',
        '返回 Open Minis 后将自动继续。'],
      notes: ['接下来需要联网签名安装包。'],
    });
    assert.equal(await page.locator('.guide').count(), 1);
    await emit(page, { t: 'guide_end' });
    assert.equal(await page.locator('.guide').count(), 0);

    const stop = page.getByRole('button', { name: '停止', exact: true });
    await stop.click();
    assert(!actions.some(action => action.path.endsWith('/stop')));
    await page.getByRole('button', { name: '再次点击以停止', exact: true }).waitFor();
    const request = page.waitForRequest(value => value.url().endsWith('/stop'));
    await page.getByRole('button', { name: '再次点击以停止', exact: true }).click();
    assert.deepEqual((await request).postDataJSON(), {});
    await emit(page, { t: 'failure', advice: '查找本机服务已超时并停止。请检查 LocalDevVPN 和开发者模式后重试，配对文件已保留。', cause: '示例错误代码 17', took: '1:00' });
    await page.getByRole('heading', { name: '✕ 已停止', exact: true }).waitFor();
    assert.equal(await page.locator('.step[data-state=active]').count(), 0);
    await page.getByText('详细信息', { exact: true }).click();
    await page.getByText('示例错误代码 17', { exact: true }).waitFor();
    await page.screenshot({ path: path.join(output, 'siboot-' + name + '-stopped.png'), fullPage: true });
    await emit(page, { t: 'end' });
    await page.getByText('siboot 已结束，可以关闭此页面。', { exact: true }).waitFor();
    assert.equal(await page.locator('#stop').isHidden(), true);
    assert.equal(await page.evaluate(() => window.fixtureStream.closed), true);
    assert.deepEqual(errors, []);
    report.scenarios.push({ name, viewport, answerRequests: actions.filter(action => action.path.endsWith('/answer')).length, protocolFieldsVerified: true });
  } finally { await page.close(); }
}

(async () => {
  fs.mkdirSync(output, { recursive: true });
  console.log(JSON.stringify({ nodePid: report.nodePid, startedAt: report.startedAt, listeningPort: null }));
  const browser = await chromium.launch({
    headless: true,
    ...(process.env.SIBOOT_TEST_BROWSER ? { executablePath: process.env.SIBOOT_TEST_BROWSER } : {}),
  });
  const timeout = setTimeout(() => browser.close(), 45000);
  try {
    await checkPage(browser, 'phone', { width: 390, height: 844 });
    await checkPage(browser, 'ipad', { width: 820, height: 1180 });
    report.passed = true;
  } finally {
    clearTimeout(timeout);
    await browser.close();
    report.browserClosed = !browser.isConnected();
    report.finishedAt = new Date().toISOString();
    fs.writeFileSync(path.join(output, 'verification.json'), JSON.stringify(report, null, 2) + '\n');
  }
  console.log('Chinese UI, typed input, question actions, progress, stop confirmation and browser cleanup passed');
})().catch(error => { console.error(error); process.exitCode = 1; });

