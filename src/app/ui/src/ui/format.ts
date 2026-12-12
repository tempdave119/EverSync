/** 展示层格式化与派生标签：纯函数，无副作用、不依赖 React。 */

export type DestinationLite =
  | { kind: "local"; path: string }
  | { kind: "s3"; endpoint: string; region: string; bucket: string; prefix: string };

export type RetentionLite =
  | { kind: "count"; keep: number }
  | { kind: "days"; days: number }
  | { kind: "unlimited" };

/** 目的地的人读形式：本地路径原样，S3 显示 s3://bucket/prefix。 */
export function destinationLabel(d: DestinationLite): string {
  return d.kind === "local" ? d.path : `s3://${d.bucket}/${d.prefix ? d.prefix + "/" : ""}`;
}

/** 保留策略的人读描述（任务行与面板共用）。 */
export function retentionLabel(r?: RetentionLite): string {
  if (!r) return "保留最近 30 个";
  if (r.kind === "count") return `保留最近 ${r.keep} 个`;
  if (r.kind === "days") return `保留最近 ${r.days} 天`;
  return "不自动清理";
}

/** 字节数 → 人读单位；数字与单位之间用不换行空格，避免拆行。 */
export function fmtBytes(n: number): string {
  const NBSP = "\u00A0";
  if (!Number.isFinite(n) || n <= 0) return `0${NBSP}B`;
  if (n < 1024) return `${Math.round(n)}${NBSP}B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return `${v >= 10 ? v.toFixed(0) : v.toFixed(1)}${NBSP}${units[i]}`;
}

/** 秒数 → 「N 分 M 秒」；未知返回破折号。 */
export function fmtDuration(sec: number): string {
  if (!Number.isFinite(sec) || sec <= 0) return "—";
  if (sec < 60) return `${Math.ceil(sec)} 秒`;
  const m = Math.floor(sec / 60);
  const s = Math.ceil(sec % 60);
  return `${m} 分 ${s} 秒`;
}

const DATE_TIME = new Intl.DateTimeFormat("zh-CN", { dateStyle: "medium", timeStyle: "short" });
const DATE_ONLY = new Intl.DateTimeFormat("zh-CN", { dateStyle: "medium" });

/** 秒级 Unix 时间戳 → 本地日期时间（不写死格式）。 */
export function fmtDateTime(sec: number): string {
  return DATE_TIME.format(new Date(sec * 1000));
}

/** 秒级 Unix 时间戳 → 本地日期。 */
export function fmtDate(sec: number): string {
  return DATE_ONLY.format(new Date(sec * 1000));
}

export type TaskState = "syncing" | "done" | "not_started" | "paused" | "error" | "locked";

export interface TaskStateInput {
  taskId: string;
  paused: boolean;
  autoSync: boolean;
  encryption: boolean;
}

export interface RuntimeLite {
  running?: boolean;
  lastResult?: string;
  hasRun?: boolean;
}

/**
 * 任务显示状态（用户定义语义）：
 * 同步中 / 已完成 / 未启动（自动同步关闭或从未跑过）/ 暂停 / 错误 / 待解锁。
 */
export function taskState(t: TaskStateInput, rt: RuntimeLite | undefined, locked: string[]): TaskState {
  if (t.paused) return "paused";
  if (rt?.running) return "syncing";
  // 加密 + 自动同步开启 + 本进程未解锁（重启后常见）：自动同步不会跑，需要输一次口令
  if (locked.includes(t.taskId)) return "locked";
  if (rt?.lastResult?.startsWith("错误")) return "error";
  if (!t.autoSync) return "not_started";
  return rt?.hasRun ? "done" : "not_started";
}
