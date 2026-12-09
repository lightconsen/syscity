import {
  createContext,
  useContext,
  useEffect,
  useState,
  type ReactNode,
} from "react";

export type Lang = "en" | "zh";

const STORAGE_KEY = "syscity-lang";

const en = {
  nav: {
    features: "Features",
    platforms: "Download",
    quickstart: "Quick Start",
    starLong: "Star on GitHub",
    starShort: "Star",
    cloud: "Syscity Cloud",
    switchTo: "中文",
    openMenu: "Open menu",
    closeMenu: "Close menu",
  },
  hero: {
    badge: "Syscity · Personal Agent",
    titleTop: "An agent that runs",
    titleBottom: "on your machine.",
    subtitle:
      "Syscity controls your desktop for real — clicking, typing, reading UI trees — and runs inside a kernel fence, so it can act on your computer without being able to wander off it. Your files, memory and knowledge bases never leave the machine; the engine sends no telemetry. Native on macOS, Windows, Linux and Android.",
    getStarted: "Get Started",
    viewOnGithub: "View on GitHub",
    copyInstall: "Copy install command",
    installNote: "macOS/Linux use the shell command; Windows uses PowerShell.",
  },
  demo: {
    chromeTitle: "syscity — agent preview",
    alt: "Syscity demo — an agent opens a terminal on a real Linux desktop, runs a command, and shows each step in the run panel",
    captionBefore: "An autonomous desktop run opens a terminal on a real Linux desktop, runs",
    captionTool: "uname -a",
    captionAfter: ", and lands every step on the panel as it happens.",
    iosCaption: "Chat, voice, camera & device tools on iOS",
    androidCaption: "Chat, voice, camera & device tools on Android",
    fullscreen: "Fullscreen",
    exitFullscreen: "Exit fullscreen",
  },
  features: {
    eyebrow: "Features",
    titleBefore: "Why",
    titleBrand: "Syscity",
    titleAfter: "?",
    lead: "Most “AI agents” are chatbots with function calling, or a cloud service driving a virtual desktop on someone else's server. Syscity runs on your machine, acts on your desktop for real, and stays inside a fence it cannot step out of.",
    items: [
      {
        title: "Your machine, not a server",
        body: "The agent runtime is your computer's process. Files, memory and knowledge bases never leave it; what leaves goes only where you point it. The engine sends no telemetry.",
      },
      {
        title: "Bounded by design",
        body: "Shell and code execution run under an OS-level write fence (macOS Seatbelt, Linux Landlock, Windows AppContainer). Writes land only in the granted workspace — and every action reports Verified, Failed, or Unverifiable, never a guess.",
      },
      {
        title: "Your desktop is the canvas",
        body: "Click buttons, type text, read UI trees, take screenshots. The agent acts on your computer — not just chat.",
      },
      {
        title: "Your browser, automated",
        body: "Navigate, fill forms, capture network requests, debug console errors with sourcemaps. The agent debugs like a developer.",
      },
      {
        title: "Native, cross-platform",
        body: "The same action ladder over each OS's own integration: UIAutomation on Windows, AX + AppleScript on macOS, AT-SPI on Linux, an accessibility-tree device tool on Android.",
      },
      {
        title: "Multiple models, one agent",
        body: "Swap between OpenAI, Anthropic, DeepSeek, GLM, Ollama, or custom endpoints. Use the right model for each task.",
      },
    ],
  },
  actionCognition: {
    titleA: "Action.",
    titleB: "Cognition.",
    lead: "An agent system bridges language models with real computing environments — an action layer, a memory layer, and a control plane.",
    actionEyebrow: "Action",
    actionTitle: "Things it does on your machine",
    actionItems: [
      "Desktop Control",
      "AppleScript",
      "Shell Commands",
      "Code Execution",
      "Browser Automation",
      "File Operations",
    ],
    cognitionEyebrow: "Cognition",
    cognitionTitle: "How it thinks and remembers",
    cognitionItems: [
      "Multi-Provider LLM",
      "Sub-Agents (ACP)",
      "Vector Memory",
      "MCP Support",
      "WASM Plugins",
    ],
  },
  platforms: {
    titleA: "Every device,",
    titleB: "one agent",
    lead: "The same local runtime and memory on every machine you own. Chat, voice, camera, and device tools on your phone — full desktop control on your computer.",
    iosAlt: "Syscity on iOS",
    androidAlt: "Syscity on Android",
    downloadCta: "Download the client",
  },
  download: {
    title: "Download",
    subtitle: "Every device, one agent",
    lead: "The same local runtime and memory on every machine you own. Chat, voice, camera, and device tools on your phone — full desktop control on your computer.",
    cloudNote: "After install, sign in to your Syscity Cloud account to use cloud models, search, and the marketplace.",
  },
  quickstart: {
    eyebrow: "Quick Start",
    titleA: "Up and running in",
    titleB: "seconds",
    lead: "No new IDE, no cloud subscription, no complex deployment. Install, configure, start — then ask your agent to take a screenshot, build a report, or automate a task.",
    readDocs: "Read the docs",
    githubReadme: "GitHub README",
    termInstalled: "installed syscity v0.2.0",
    termConfigured: "configured providers.openai.api_key",
    termRunning: "gateway running at http://127.0.0.1:18080",
  },
  footer: {
    tagline: "A personal agent that runs on your own machine — acts on your desktop, inside a fence it cannot step out of.",
    product: "Product",
    community: "Community",
    features: "Features",
    platforms: "Platforms",
    quickstart: "Quick Start",
    documentation: "Documentation",
    cloud: "Syscity Cloud",
    license: "Apache-2.0 Licensed · Open Source",
    privacy: "Privacy",
    terms: "Terms",
  },
};

export type Dict = typeof en;

const zh: Dict = {
  nav: {
    features: "功能",
    platforms: "下载",
    quickstart: "快速开始",
    starLong: "在 GitHub 上点赞",
    starShort: "Star",
    cloud: "Syscity 云端",
    switchTo: "EN",
    openMenu: "打开菜单",
    closeMenu: "关闭菜单",
  },
  hero: {
    badge: "Syscity · 个人智能体",
    titleTop: "一个跑在你自己机器上",
    titleBottom: "的智能体。",
    subtitle:
      "Syscity 真正操控你的桌面——点击、输入、读取 UI 树——并运行在内核围栏之内，所以它能替你操作电脑，却无法越界。文件、记忆和知识库永不离机，引擎不上报任何遥测。原生支持 macOS、Windows、Linux 和 Android。",
    getStarted: "开始使用",
    viewOnGithub: "在 GitHub 查看",
    copyInstall: "复制安装命令",
    installNote: "macOS/Linux 用 shell 命令；Windows 用 PowerShell。",
  },
  demo: {
    chromeTitle: "syscity — 智能体预览",
    alt: "Syscity 演示——智能体在一台真实的 Linux 桌面上打开终端、执行命令，并在运行面板中逐步展示",
    captionBefore: "自主桌面运行在一台真实的 Linux 桌面上打开终端，执行",
    captionTool: "uname -a",
    captionAfter: "，每一步都实时落在面板上。",
    iosCaption: "iOS 上的聊天、语音、相机与设备工具",
    androidCaption: "Android 上的聊天、语音、相机与设备工具",
    fullscreen: "全屏",
    exitFullscreen: "退出全屏",
  },
  features: {
    eyebrow: "功能",
    titleBefore: "为什么选择",
    titleBrand: "Syscity",
    titleAfter: "？",
    lead: "市面上大多数“AI 智能体”要么是带函数调用的聊天机器人，要么是跑在别人服务器上、操作虚拟桌面的云服务。Syscity 跑在你自己的机器上，真正替你操作桌面，并被约束在一道它无法越出的围栏之内。",
    items: [
      {
        title: "在你自己机器上，而非服务器",
        body: "智能体运行时就是你电脑上的进程。文件、记忆和知识库永不离机；只有你指向的地方会收到内容。引擎不上报任何遥测。",
      },
      {
        title: "设计上就有边界",
        body: "Shell 与代码执行跑在操作系统级写围栏之下（macOS Seatbelt、Linux Landlock、Windows AppContainer）。写入只落在授权的工作区里，且每个动作都报告 Verified / Failed / Unverifiable，从不靠猜。",
      },
      {
        title: "桌面就是画布",
        body: "点击按钮、输入文字、读取 UI 树、截取屏幕。智能体直接操作你的电脑，而不只是陪你聊天。",
      },
      {
        title: "浏览器自动化",
        body: "导航、填表单、抓网络请求、结合 sourcemap 排查控制台报错。智能体像开发者一样调试。",
      },
      {
        title: "原生，跨平台",
        body: "同一套动作阶梯，分别接在各自 OS 的原生集成上：Windows 的 UIAutomation、macOS 的 AX + AppleScript、Linux 的 AT-SPI、Android 的无障碍树设备工具。",
      },
      {
        title: "多模型，同一个智能体",
        body: "在 OpenAI、Anthropic、DeepSeek、GLM、Ollama 或自定义端点之间自由切换，为每个任务选最合适的模型。",
      },
    ],
  },
  actionCognition: {
    titleA: "行动。",
    titleB: "认知。",
    lead: "智能体系统把大语言模型与真实计算环境连接起来——一层行动、一层记忆，外加一个控制平面。",
    actionEyebrow: "行动",
    actionTitle: "它在你的机器上做的事",
    actionItems: [
      "桌面控制",
      "AppleScript",
      "Shell 命令",
      "代码执行",
      "浏览器自动化",
      "文件操作",
    ],
    cognitionEyebrow: "认知",
    cognitionTitle: "它如何思考与记忆",
    cognitionItems: [
      "多供应商 LLM",
      "子智能体（ACP）",
      "向量记忆",
      "MCP 支持",
      "WASM 插件",
    ],
  },
  platforms: {
    titleA: "每一台设备，",
    titleB: "同一个智能体",
    lead: "你拥有的每台机器上，都是同一套本地运行时和同一份记忆。手机上有聊天、语音、相机和设备工具，电脑上则是完整的桌面控制。",
    iosAlt: "iOS 上的 Syscity",
    androidAlt: "Android 上的 Syscity",
    downloadCta: "下载客户端",
  },
  download: {
    title: "下载",
    subtitle: "每一台设备，同一个智能体",
    lead: "你拥有的每台机器上，都是同一套本地运行时和同一份记忆。手机上有聊天、语音、相机和设备工具，电脑上则是完整的桌面控制。",
    cloudNote: "安装后登录你的 Syscity 云端账号，即可使用云模型、搜索与市场。",
  },
  quickstart: {
    eyebrow: "快速开始",
    titleA: "几秒钟内",
    titleB: "跑起来",
    lead: "不需要新的 IDE，不需要云订阅，也没有复杂的部署。安装、配置、启动——然后让智能体帮你截个屏、生成一份报告，或者自动完成一项任务。",
    readDocs: "阅读文档",
    githubReadme: "GitHub README",
    termInstalled: "已安装 syscity v0.2.0",
    termConfigured: "已配置 providers.openai.api_key",
    termRunning: "网关运行于 http://127.0.0.1:18080",
  },
  footer: {
    tagline: "跑在你自己机器上的个人智能体——替你操作桌面，却困在一道无法越出的围栏里。",
    product: "产品",
    community: "社区",
    features: "功能",
    platforms: "平台",
    quickstart: "快速开始",
    documentation: "文档",
    cloud: "Syscity 云端",
    license: "Apache-2.0 许可 · 开源",
    privacy: "隐私",
    terms: "条款",
  },
};

const dicts: Record<Lang, Dict> = { en, zh };

function detectInitialLang(): Lang {
  try {
    const saved = localStorage.getItem(STORAGE_KEY);
    if (saved === "en" || saved === "zh") return saved;
  } catch {
    /* storage unavailable — fall through */
  }
  const nav = typeof navigator !== "undefined" ? navigator.language : "en";
  return nav.toLowerCase().startsWith("zh") ? "zh" : "en";
}

interface LangContextValue {
  lang: Lang;
  setLang: (lang: Lang) => void;
  t: Dict;
}

const LangContext = createContext<LangContextValue>({
  lang: "en",
  setLang: () => {},
  t: en,
});

export function LangProvider({ children }: { children: ReactNode }) {
  // The page is prerendered at build time in English, so the first client
  // render must also be English: picking the visitor's language here (from
  // storage or `navigator`) would make the hydrated tree disagree with the
  // server's HTML for every Chinese visitor, and React answers a mismatch by
  // throwing the subtree away. The real language is resolved in the effect
  // below instead — one frame of English for a zh visitor, against a blank
  // page until the bundle loads as it was before prerendering.
  const [lang, setLangState] = useState<Lang>("en");

  useEffect(() => {
    setLangState((current) => {
      const detected = detectInitialLang();
      return detected === current ? current : detected;
    });
  }, []);

  useEffect(() => {
    document.documentElement.lang = lang === "zh" ? "zh-CN" : "en";
  }, [lang]);

  const setLang = (next: Lang) => {
    setLangState(next);
    try {
      localStorage.setItem(STORAGE_KEY, next);
    } catch {
      /* storage unavailable — ignore */
    }
  };

  return (
    <LangContext.Provider value={{ lang, setLang, t: dicts[lang] }}>
      {children}
    </LangContext.Provider>
  );
}

export function useLanguage(): LangContextValue {
  return useContext(LangContext);
}

/** The Syscity Cloud URL with the current language as a `?lang=` query param,
 * so the console picks up the same language on navigation. */
export function cloudUrl(lang: Lang): string {
  return `https://cloud.syscity.net/?lang=${lang}`;
}
