import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import "./App.css";

// 白屏自诊断：若 React 未挂载或运行时抛错，至少把错误打在页面上而不是一片空白
function showFatal(message: string) {
  const root = document.getElementById("root");
  if (root && root.childElementCount === 0) {
    const pre = document.createElement("pre");
    pre.style.padding = "24px";
    pre.style.color = "var(--err, #a73d2e)";
    pre.style.whiteSpace = "pre-wrap";
    pre.textContent = `EverSync 界面加载失败：\n${message}`;
    root.appendChild(pre);
  }
}
window.addEventListener("error", (e) => showFatal(`${e.message}（${e.filename}:${e.lineno}）`));
window.addEventListener("unhandledrejection", (e) => showFatal(String(e.reason)));

/** 渲染错误边界：把组件堆栈直接显示在页面上，避免只看到一行 TypeError。 */
class ErrorBoundary extends React.Component<
  { children: React.ReactNode },
  { error: Error | null }
> {
  state = { error: null as Error | null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  render() {
    if (this.state.error) {
      return (
        <pre style={{ padding: 24, color: "var(--err, #a73d2e)", whiteSpace: "pre-wrap", fontSize: 12 }}>
          {`EverSync 界面渲染错误：\n${this.state.error.message}\n\n${this.state.error.stack ?? ""}`}
        </pre>
      );
    }
    return this.props.children;
  }
}

// 不使用 StrictMode：桌面应用无并发特性收益，而开发模式双执行副作用/updater
// 在 Tauri WebView 下曾引发状态队列异常（undefined prev），得不偿失。
ReactDOM.createRoot(document.getElementById("root")!).render(
  <ErrorBoundary>
    <App />
  </ErrorBoundary>,
);
