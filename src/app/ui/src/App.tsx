import { useEffect, useRef, useState } from "react";
import { confirm, open, save } from "@tauri-apps/plugin-dialog";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  isEnabled as autostartIsEnabled,
  enable as autostartEnable,
  disable as autostartDisable,
} from "@tauri-apps/plugin-autostart";

type Destination =
  | { kind: "local"; path: string }
  | { kind: "s3"; endpoint: string; region: string; bucket: string; prefix: string };

/** 快照保留策略（FR-27，与后端 RetentionPolicy 对应）。 */
type RetentionPolicy =
  | { kind: "count"; keep: number }
  | { kind: "days"; days: number }
  | { kind: "unlimited" };

interface TaskEntry {
  taskId: string;
  name: string;
  sourcePath: string;
  destination: Destination;
  excludes: string[];
  encryption: boolean;
  passwordInKeychain: boolean;
  autoSync: boolean;
  paused: boolean;
  createdAt: number;
  /** 快照保留策略（FR-27）；旧注册表缺字段时后端按默认 30 回退。 */
  retention: RetentionPolicy;
}

/// S3 兼容服务商预设（FR-12）：OSS / COS / OBS 与 AWS / MinIO 共用同一后端，
/// 差异只在 endpoint 与 region 命名规则，选择后自动填充、仍可手改。
interface S3Provider {
  id: string;
  label: string;
  defaultRegion: string;
  endpoint: (region: string) => string;
  hint: string;
}

const S3_PROVIDERS: S3Provider[] = [
  {
    id: "aws",
    label: "AWS S3",
    defaultRegion: "us-east-1",
    endpoint: (r) => `https://s3.${r}.amazonaws.com`,
    hint: "endpoint 随区域变化：https://s3.<region>.amazonaws.com",
  },
  {
    id: "aliyun",
    label: "阿里云 OSS",
    defaultRegion: "oss-cn-hangzhou",
    endpoint: (r) => `https://${r}.aliyuncs.com`,
    hint: "region 形如 oss-cn-hangzhou，endpoint = https://<region>.aliyuncs.com",
  },
  {
    id: "tencent",
    label: "腾讯云 COS",
    defaultRegion: "ap-guangzhou",
    endpoint: (r) => `https://cos.${r}.myqcloud.com`,
    hint: "region 形如 ap-guangzhou，endpoint = https://cos.<region>.myqcloud.com",
  },
  {
    id: "huawei",
    label: "华为云 OBS",
    defaultRegion: "cn-north-4",
    endpoint: (r) => `https://obs.${r}.myhuaweicloud.com`,
    hint: "region 形如 cn-north-4，endpoint = https://obs.<region>.myhuaweicloud.com",
  },
  {
    id: "minio",
    label: "MinIO / 自建",
    defaultRegion: "us-east-1",
    endpoint: () => "http://127.0.0.1:9000",
    hint: "自建 S3 兼容服务，endpoint 填实际地址（含协议与端口）",
  },
  {
    id: "custom",
    label: "其他 / 自定义",
    defaultRegion: "us-east-1",
    endpoint: () => "",
    hint: "手动填写 endpoint 与 region（参考服务商 S3 兼容文档）",
  },
];

function destinationLabel(d: Destination): string {
  return d.kind === "local" ? d.path : `s3://${d.bucket}/${d.prefix ? d.prefix + "/" : ""}`;
}

/** 保留策略的人读描述（任务行与面板共用）。 */
function retentionLabel(r?: RetentionPolicy): string {
  if (!r) return "保留最近 30 个";
  if (r.kind === "count") return `保留最近 ${r.keep} 个`;
  if (r.kind === "days") return `保留最近 ${r.days} 天`;
  return "不自动清理";
}

/** 把前端侧的通道状态写进后端日志：webview 无法直接写盘，排查只能靠这条回传。 */
function uiLog(message: string) {
  void invoke("ui_log", { message }).catch(() => {});
}

/** 超过这个文件数就提示改用对象存储（FR-16）：大量小文件在本地/云盘目录下开销高。 */
const MANY_FILES_THRESHOLD = 50_000;

/** 字节数 → 人读单位（进度与速率共用）。 */
function fmtBytes(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0 B";
  if (n < 1024) return `${Math.round(n)} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return `${v >= 10 ? v.toFixed(0) : v.toFixed(1)} ${units[i]}`;
}

/** 秒数 → 「N 分 M 秒」；未知返回破折号。 */
function fmtDuration(sec: number): string {
  if (!Number.isFinite(sec) || sec <= 0) return "—";
  if (sec < 60) return `${Math.ceil(sec)} 秒`;
  const m = Math.floor(sec / 60);
  const s = Math.ceil(sec % 60);
  return `${m} 分 ${s} 秒`;
}

// design §9 事件流（UI 消费口径，与同步历史一致）
interface SnapshotInfo {
  objName: string;
  createdAt: number;
  parent: string | null;
  fileCount: number;
}

interface RestoreStats {
  totalFiles: number;
  restored: number;
  verified: number;
  mismatched: string[];
  failed: [string, string][];
  /** 用户中途取消（FR-47） */
  cancelled: boolean;
}

interface SyncStatus {
  taskId: string;
  running: boolean;
  message: string;
  stats?: {
    scannedFiles: number;
    changedFiles: number;
    unchangedFiles: number;
    removedFiles: number;
    uploadedBlocks: number;
    failed: [string, string][];
  };
}

interface TaskKeysInfo {
  hasPassword: boolean;
  hasKeyfile: boolean;
  passwordInKeychain: boolean;
}

interface GcStats {
  keptSnapshots: number;
  snapshotsMarked: number;
  snapshotsDeleted: number;
  blocksMarked: number;
  blocksDeleted: number;
}

interface EngineEventDto {
  kind:
    | "scanStart" | "fileProgress" | "fileDone" | "fileFailed" | "roundDone" | "roundError"
    | "restoreProgress" | "fileRestored" | "fileRestoreFailed" | "restoreDone"
    | "preparing" | "scanDone";
  taskId: string;
  relPath?: string;
  bytesRead?: number;
  bytesWritten?: number;
  reason?: string;
  message?: string;
  totalFiles?: number;
  /** 本轮总明文字节（scanDone 事件，速率与剩余量的分母）。 */
  totalBytes?: number;
  /** 单文件大小（fileDone 事件，用于累计字节进度）。 */
  size?: number;
  restoreStats?: RestoreStats;
  stats?: {
    scannedFiles: number;
    changedFiles: number;
    unchangedFiles: number;
    removedFiles: number;
    failed: [string, string][];
    uploadedBlocks: number;
    overwrittenBlocks: number;
    snapshotName: string | null;
  };
}

interface TaskRuntime {
  running: boolean;
  lastLine: string;
  lastResult?: string;
  /** 最近完成的文件（最多 5 条，供用户确认同步了哪些内容）。 */
  recent?: string[];
  /** 本轮总文件数（扫描完成后由 scanDone 事件给出）。 */
  totalFiles?: number;
  /** 本轮总明文字节（scanDone 给出的字节分母）。 */
  totalBytes?: number;
  /** 已完成字节（fileDone 逐个累加）。 */
  doneBytes?: number;
  /** 本轮开始时刻（scanDone 时记录，用来算速率）。 */
  startedAt?: number;
  /** 本轮已完成文件数（fileDone 累计）。 */
  doneFiles?: number;
  /** 失败文件与原因（同步或恢复）：逐条可见，不静默。 */
  failed?: [string, string][];
}

// 换机导入（FR-42）：目的地里发现的候选任务（仅元信息）
interface ImportCandidate {
  taskId: string;
  createdAt: number;
  appVersion: string;
  encrypted: boolean;
  snapshotCount: number;
  hasHead: boolean;
}

interface ImportScan {
  candidates: ImportCandidate[];
  skipped: [string, string][];
}

/** 一轮同步的历史记录（FR-32，与后端 HistoryRecord 对应）。 */
interface HistoryRow {
  at: number;
  scannedFiles: number;
  changedFiles: number;
  unchangedFiles: number;
  uploadedBlocks: number;
  uploadedBytes: number;
  failedCount: number;
  snapshot: string | null;
}

// F-07.3：任务列表 + 手动触发同步 + 进度展示（FR-07 / FR-23 / FR-30~32）
export default function App() {
  const [tasks, setTasks] = useState<TaskEntry[]>([]);
  const [view, setView] = useState<"list" | "create" | "import">("list");
  const [message, setMessage] = useState("");

  const [name, setName] = useState("");
  const [sourcePath, setSourcePath] = useState("");
  const [destPath, setDestPath] = useState("");
  const [destKind, setDestKind] = useState<"local" | "s3">("local");
  const [s3Provider, setS3Provider] = useState("aws");
  const [s3Endpoint, setS3Endpoint] = useState("");
  const [s3Region, setS3Region] = useState("us-east-1");
  const [s3Bucket, setS3Bucket] = useState("");
  const [s3Prefix, setS3Prefix] = useState("eversync");
  const [s3AccessKey, setS3AccessKey] = useState("");
  const [s3SecretKey, setS3SecretKey] = useState("");

  function applyS3Provider(id: string) {
    setS3Provider(id);
    const preset = S3_PROVIDERS.find((p) => p.id === id);
    if (!preset) return;
    setS3Region(preset.defaultRegion);
    const endpoint = preset.endpoint(preset.defaultRegion);
    if (endpoint) setS3Endpoint(endpoint);
  }
  const [excludes, setExcludes] = useState("node_modules/\n.DS_Store");
  const [encryption, setEncryption] = useState(true);
  const [password, setPassword] = useState("");
  const [rememberPassword, setRememberPassword] = useState(true);
  const [autoSync, setAutoSync] = useState(true);
  const [busy, setBusy] = useState(false);
  // 开机自启（FR-04）：状态来自系统，不在本地配置里
  const [autoStart, setAutoStart] = useState(false);

  useEffect(() => {
    void autostartIsEnabled()
      .then(setAutoStart)
      .catch(() => setAutoStart(false));
  }, []);

  async function toggleAutoStart() {
    try {
      if (autoStart) {
        await autostartDisable();
        setAutoStart(false);
        setMessage("已关闭开机自启");
      } else {
        await autostartEnable();
        setAutoStart(true);
        setMessage("已开启开机自启");
      }
    } catch (e) {
      setMessage(`切换开机自启失败：${e}`);
    }
  }

  // taskId → 运行态；passwordPrompt：需要口令的任务 id（未记住口令的加密任务）
  const [runtime, setRuntime] = useState<Record<string, TaskRuntime>>({});
  const [passwordPrompt, setPasswordPrompt] = useState<string | null>(null);
  const [promptPassword, setPromptPassword] = useState("");
  const [promptKeyfile, setPromptKeyfile] = useState("");
  // 只记录第一条业务事件：通道能用与否一条就够，也不必让每条 fileProgress 都走 IPC
  const firstEngineEvent = useRef(false);

  // 密钥管理面板（FR-39 / FR-41）
  // 删除被「运行中」挡住时，展示强制删除入口（疑似卡死的出路）
  const [forceDeleteId, setForceDeleteId] = useState<string | null>(null);
  // 需要解锁才能自动同步的加密任务（重启后无内存口令）
  const [lockedIds, setLockedIds] = useState<string[]>([]);
  const [keysPanel, setKeysPanel] = useState<string | null>(null);
  const [keysInfo, setKeysInfo] = useState<TaskKeysInfo | null>(null);
  const [oldPw, setOldPw] = useState("");
  const [newPw, setNewPw] = useState("");
  const [newPw2, setNewPw2] = useState("");
  const [kfPw, setKfPw] = useState("");
  const [keysMsg, setKeysMsg] = useState("");

  // 恢复向导（FR-42~46）：taskId → 面板展开
  const [restoreTaskId, setRestoreTaskId] = useState<string | null>(null);
  const [restorePassword, setRestorePassword] = useState("");
  const [restoreKeyfile, setRestoreKeyfile] = useState("");
  const [snapshots, setSnapshots] = useState<SnapshotInfo[]>([]);
  const [selectedSnap, setSelectedSnap] = useState("");
  const [restoreTarget, setRestoreTarget] = useState("");
  /** 只恢复该子目录或单个文件（wbs 17.2）；空 = 整个快照。 */
  const [restorePathPrefix, setRestorePathPrefix] = useState("");
  const [allowOverwrite, setAllowOverwrite] = useState(false);
  const [restoreMsg, setRestoreMsg] = useState("");
  /** 该快照中有、当前版本已删除的文件（FR-29 虚拟回收站）。 */
  const [deletedFiles, setDeletedFiles] = useState<{ path: string; size: number }[]>([]);
  const [deletedMsg, setDeletedMsg] = useState("");

  // 换机导入（FR-42）：扫描目的地 → 选任务 → 重填名称与源目录 → 导入
  const [importDest, setImportDest] = useState("");
  const [importScan, setImportScan] = useState<ImportScan | null>(null);
  const [importPick, setImportPick] = useState<ImportCandidate | null>(null);
  const [importName, setImportName] = useState("");
  const [importSource, setImportSource] = useState("");
  const [importExcludes, setImportExcludes] = useState("node_modules/\n.DS_Store");
  const [importAutoSync, setImportAutoSync] = useState(false);
  const [importPassword, setImportPassword] = useState("");
  const [importKeyfile, setImportKeyfile] = useState("");
  const [importRemember, setImportRemember] = useState(true);
  const [importBusy, setImportBusy] = useState(false);
  const [importMsg, setImportMsg] = useState("");

  // 同步历史（FR-32）：按任务展开最近若干轮
  const [historyTaskId, setHistoryTaskId] = useState<string | null>(null);
  const [historyRows, setHistoryRows] = useState<HistoryRow[]>([]);
  const [historyMsg, setHistoryMsg] = useState("");

  // 保留策略（FR-27）：按任务展开填写
  const [retentionTaskId, setRetentionTaskId] = useState<string | null>(null);
  const [retentionKind, setRetentionKind] = useState<"count" | "days" | "unlimited">("count");
  const [retentionValue, setRetentionValue] = useState("30");
  const [retentionMsg, setRetentionMsg] = useState("");

  // 任务编辑（FR-08）：名称 / 源目录 / 排除规则（目的地不可改）
  const [editTaskId, setEditTaskId] = useState<string | null>(null);
  const [editName, setEditName] = useState("");
  const [editSource, setEditSource] = useState("");
  const [editExcludes, setEditExcludes] = useState("");
  const [editBusy, setEditBusy] = useState(false);
  const [editMsg, setEditMsg] = useState("");

  // 首次挂载即加载任务列表（此前只在切换视图时刷新，导致启动后看不到已有任务）
  useEffect(() => {
    void (async () => {
      await refreshTasks();
      // 恢复「运行中」状态：窗口可能在前一轮同步进行中才打开/重载
      try {
        const ids = await invoke<string[]>("running_task_ids");
        if (ids.length > 0) {
          setRuntime((prev) => {
            const base = prev ?? {};
            const next = { ...base };
            for (const id of ids) {
              next[id] = { ...(next[id] ?? { running: false, lastLine: "" }), running: true, lastLine: "同步进行中（进度从下一事件起更新）…" };
            }
            return next;
          });
        }
      } catch {
        // Tauri 未就绪时忽略
      }
    })();
  }, []);

  useEffect(() => {
    const unlisten = listen<EngineEventDto>("engine-event", (e) => {
      const ev = e.payload;
      if (!firstEngineEvent.current && ev.taskId !== "ui-probe") {
        firstEngineEvent.current = true;
        uiLog(`[engine-event] 前端收到首个业务事件 kind=${ev.kind} task=${ev.taskId}`);
      }
      setRuntime((prev) => {
        // 防御：React 更新队列理论上不会给 undefined，但一旦发生会把整个状态置空
        const base = prev ?? {};
        const cur = base[ev.taskId] ?? { running: false, lastLine: "" };
        switch (ev.kind) {
          case "preparing":
            return {
              ...base,
              [ev.taskId]: {
                ...cur,
                running: true,
                lastLine: "正在解锁并准备（若系统弹出钥匙串请求，请选择「始终允许」）…",
                lastResult: undefined,
                recent: [],
                totalFiles: undefined,
                totalBytes: undefined,
                doneFiles: 0,
                doneBytes: 0,
                startedAt: undefined,
                failed: [],
              },
            };
          case "scanStart":
            return {
              ...base,
              [ev.taskId]: {
                ...cur,
                running: true,
                lastLine: "扫描源目录…",
                lastResult: undefined,
                recent: [],
                totalFiles: undefined,
                totalBytes: undefined,
                doneFiles: 0,
                doneBytes: 0,
                startedAt: undefined,
                failed: [],
              },
            };
          case "scanDone":
            return {
              ...base,
              [ev.taskId]: {
                ...cur,
                totalFiles: ev.totalFiles,
                totalBytes: ev.totalBytes,
                doneFiles: 0,
                doneBytes: 0,
                startedAt: Date.now(),
                lastLine: `共 ${ev.totalFiles} 个文件待处理…`,
              },
            };
          case "fileProgress":
            return { ...base, [ev.taskId]: { ...cur, lastLine: `${ev.relPath} ${ev.bytesRead} 字节` } };
          case "fileDone":
            return {
              ...base,
              [ev.taskId]: {
                ...cur,
                lastLine: `已完成 ${ev.relPath}`,
                doneFiles: (cur.doneFiles ?? 0) + 1,
                doneBytes: (cur.doneBytes ?? 0) + (ev.size ?? 0),
                recent: [ev.relPath ?? "", ...(cur.recent ?? [])].slice(0, 5),
              },
            };
          case "fileFailed":
            return {
              ...base,
              [ev.taskId]: {
                ...cur,
                lastLine: `失败 ${ev.relPath}：${ev.reason}`,
                failed: [...(cur.failed ?? []), [ev.relPath ?? "", ev.reason ?? ""]],
              },
            };
          case "roundDone": {
            const s = ev.stats!;
            const failedNote = s.failed.length > 0 ? `，失败 ${s.failed.length} 个文件` : "";
            return {
              ...base,
              [ev.taskId]: {
                running: false,
                lastLine: "",
                // 完成后保留本轮最近文件，方便回看「同步了哪些」
                recent: cur.recent,
                lastResult: `扫描 ${s.scannedFiles} · 变更 ${s.changedFiles} ·  未变 ${s.unchangedFiles} · 上传块 ${s.uploadedBlocks}${failedNote}${
                  s.scannedFiles > MANY_FILES_THRESHOLD
                    ? " · 文件数较多，建议改用对象存储"
                    : ""
                }`,
                failed: s.failed,
              },
            };
          }
          case "roundError":
            return {
              ...base,
              [ev.taskId]: {
                running: false,
                lastLine: "",
                lastResult: `错误：${ev.message}`,
                // 保留已记录的单文件失败（整轮出错不代表那些失败没发生）
                failed: cur.failed,
              },
            };
          case "restoreProgress":
            return { ...base, [ev.taskId]: { ...cur, lastLine: `恢复中 ${ev.relPath} ${ev.bytesWritten} 字节` } };
          case "fileRestored":
            return { ...base, [ev.taskId]: { ...cur, lastLine: `已恢复 ${ev.relPath}` } };
          case "fileRestoreFailed":
            return { ...base, [ev.taskId]: { ...cur, lastLine: `恢复失败 ${ev.relPath}：${ev.reason}` } };
          case "restoreDone": {
            const s = ev.restoreStats!;
            const parts = [`恢复 ${s.restored}/${s.totalFiles}`, `校验通过 ${s.verified}`];
            if (s.cancelled) parts.unshift("已取消");
            if (s.mismatched.length > 0) parts.push(`内容不符 ${s.mismatched.length}`);
            if (s.failed.length > 0) parts.push(`失败 ${s.failed.length}`);
            return {
              ...base,
              [ev.taskId]: {
                running: false,
                lastLine: "",
                lastResult: parts.join(" · "),
                failed: s.failed,
              },
            };
          }
          // 未知事件类型绝不能返回 undefined（会把整个 runtime 置空，进而崩溃）
          default:
            return base;
        }
      });
    });
    void unlisten
      .then(() => uiLog("[engine-event] 前端监听已注册"))
      .catch((e) => uiLog(`[engine-event] 前端监听注册失败：${String(e)}`));
    return () => {
      void unlisten.then((f) => f());
    };
  }, []);

  // 事件通道自检：监听注册成功后请后端立即广播一次探针，两端各留一条日志。
  // 只出现「后端已广播探针」而无「前端收到探针」= webview 侧收不到事件。
  useEffect(() => {
    const probe = listen<{ at: number }>("ui-probe", (e) => {
      uiLog(`[ui-probe] 前端收到探针 at=${e.payload.at}`);
    });
    void probe
      .then(() => invoke("ui_probe"))
      .catch((e) => uiLog(`[ui-probe] 监听或请求失败：${String(e)}`));
    return () => {
      void probe.then((f) => f());
    };
  }, []);

  // 状态轮询兜底：事件通道异常时仍能看到「是否在跑 / 最近一轮结果」
  useEffect(() => {
    const timer = window.setInterval(() => {
      void (async () => {
        try {
          const [list, locked] = await Promise.all([
            invoke<SyncStatus[]>("sync_statuses"),
            invoke<string[]>("locked_task_ids"),
          ]);
          setLockedIds(locked);
          if (list.length === 0) return;
          setRuntime((prev) => {
            const base = prev ?? {};
            const next = { ...base };
            for (const s of list) {
              const cur = next[s.taskId] ?? { running: false, lastLine: "" };
              if (s.running) {
                const line =
                  cur.lastLine && cur.lastLine !== "启动中…" ? cur.lastLine : "同步进行中…";
                next[s.taskId] = { ...cur, running: true, lastLine: line };
              } else {
                const failedNote =
                  s.stats && s.stats.failed.length > 0 ? `，失败 ${s.stats.failed.length} 个文件` : "";
                const result = s.stats
                  ? `扫描 ${s.stats.scannedFiles} · 变更 ${s.stats.changedFiles} · 未变 ${s.stats.unchangedFiles} · 上传块 ${s.stats.uploadedBlocks}${failedNote}`
                  : s.message || cur.lastResult;
                next[s.taskId] = {
                  ...cur,
                  running: false,
                  lastLine: "",
                  lastResult: result,
                  failed: s.stats?.failed ?? cur.failed,
                };
              }
            }
            return next;
          });
        } catch {
          // 忽略轮询失败（应用退出/未就绪等）
        }
      })();
    }, 1500);
    return () => window.clearInterval(timer);
  }, []);

  async function refreshTasks() {
    try {
      setTasks(await invoke<TaskEntry[]>("list_tasks"));
      // 成功时清掉上一次「读取失败」的残留提示
      setMessage((m) => (m.startsWith("读取任务列表失败") ? "" : m));
    } catch (e) {
      setMessage(`读取任务列表失败：${e}`);
    }
  }

  async function pickDir(which: "source" | "dest") {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") {
      if (which === "source") setSourcePath(selected);
      else setDestPath(selected);
    }
  }

  // ---- 换机导入（FR-42）----

  async function pickImportDir(which: "dest" | "source") {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected !== "string") return;
    if (which === "dest") setImportDest(selected);
    else setImportSource(selected);
  }

  async function pickImportKeyfile() {
    const selected = await open({ multiple: false });
    if (typeof selected === "string") setImportKeyfile(selected);
  }

  function selectImportCandidate(c: ImportCandidate) {
    setImportPick(c);
    // 备份里不存任务名与源路径（避免泄露元信息）：只能给一个可改的默认名
    setImportName(`导入的任务 ${c.taskId.slice(0, 8)}`);
    setImportPassword("");
    setImportKeyfile("");
    setImportMsg("");
  }

  async function scanImport() {
    setImportMsg("");
    setImportPick(null);
    setImportScan(null);
    if (!importDest.trim()) {
      setImportMsg("先选择备份所在的目的地目录");
      return;
    }
    setImportBusy(true);
    try {
      const r = await invoke<ImportScan>("scan_importable_tasks", {
        destinationPath: importDest.trim(),
      });
      setImportScan(r);
      if (r.candidates.length === 1) {
        selectImportCandidate(r.candidates[0]);
      } else if (r.candidates.length === 0) {
        setImportMsg(
          r.skipped.length > 0 ? "未发现可导入任务；有目录被跳过，原因见下方" : "这个目录里没有可导入的备份",
        );
      }
    } catch (e) {
      setImportMsg(`扫描失败：${e}`);
    } finally {
      setImportBusy(false);
    }
  }

  async function submitImport() {
    if (!importPick) return;
    setImportBusy(true);
    setImportMsg("");
    try {
      const r = await invoke<{ taskId: string; snapshotCount: number; warnings: string[] }>(
        "import_task",
        {
          params: {
            destinationPath: importDest.trim(),
            taskId: importPick.taskId,
            name: importName.trim(),
            sourcePath: importSource,
            excludes: importExcludes.split("\n").map((s) => s.trim()).filter(Boolean),
            autoSync: importAutoSync,
            password: importPick.encrypted ? importPassword : null,
            keyfilePath: importPick.encrypted && importKeyfile ? importKeyfile : null,
            rememberPassword: importPick.encrypted && importRemember,
          },
        },
      );
      const note = r.warnings.length > 0 ? `（${r.warnings.join("；")}）` : "";
      setMessage(`已导入「${importName.trim()}」，可恢复 ${r.snapshotCount} 个版本${note}`);
      setImportScan(null);
      setImportPick(null);
      setView("list");
      await refreshTasks();
    } catch (e) {
      setImportMsg(`导入失败：${e}`);
    } finally {
      setImportBusy(false);
    }
  }

  async function toggleHistory(t: TaskEntry) {
    if (historyTaskId === t.taskId) {
      setHistoryTaskId(null);
      return;
    }
    setHistoryTaskId(t.taskId);
    setHistoryRows([]);
    setHistoryMsg("");
    try {
      const rows = await invoke<HistoryRow[]>("list_sync_history", {
        taskId: t.taskId,
        limit: 20,
      });
      setHistoryRows(rows);
    } catch (e) {
      setHistoryMsg(`读取同步历史失败：${e}`);
    }
  }

  function openRetention(t: TaskEntry) {
    if (retentionTaskId === t.taskId) {
      setRetentionTaskId(null);
      return;
    }
    setRetentionTaskId(t.taskId);
    setRetentionMsg("");
    const r = t.retention;
    if (r?.kind === "days") {
      setRetentionKind("days");
      setRetentionValue(String(r.days));
    } else if (r?.kind === "unlimited") {
      setRetentionKind("unlimited");
      setRetentionValue("");
    } else {
      setRetentionKind("count");
      setRetentionValue(String(r?.kind === "count" ? r.keep : 30));
    }
  }

  async function saveRetention(t: TaskEntry) {
    const n = Number.parseInt(retentionValue, 10);
    if (retentionKind !== "unlimited" && (!Number.isFinite(n) || n < 1)) {
      setRetentionMsg("数量 / 天数需为 ≥ 1 的整数");
      return;
    }
    const policy: RetentionPolicy =
      retentionKind === "count"
        ? { kind: "count", keep: n }
        : retentionKind === "days"
          ? { kind: "days", days: n }
          : { kind: "unlimited" };
    try {
      await invoke("set_task_retention", { taskId: t.taskId, policy });
      setRetentionMsg("已保存（下次 GC 生效）");
      await refreshTasks();
    } catch (e) {
      setRetentionMsg(`保存失败：${e}`);
    }
  }

  function openEdit(t: TaskEntry) {
    if (editTaskId === t.taskId) {
      setEditTaskId(null);
      return;
    }
    setEditTaskId(t.taskId);
    setEditName(t.name);
    setEditSource(t.sourcePath);
    setEditExcludes(t.excludes.join("\n"));
    setEditMsg("");
  }

  async function pickEditSource() {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") setEditSource(selected);
  }

  async function saveEdit(t: TaskEntry) {
    if (!editName.trim() || !editSource.trim()) {
      setEditMsg("名称与源目录不能为空");
      return;
    }
    setEditBusy(true);
    setEditMsg("");
    try {
      await invoke("update_task", {
        taskId: t.taskId,
        name: editName.trim(),
        sourcePath: editSource.trim(),
        excludes: editExcludes
          .split("\n")
          .map((s) => s.trim())
          .filter(Boolean),
      });
      setEditMsg("已保存");
      await refreshTasks();
    } catch (e) {
      setEditMsg(`保存失败：${e}`);
    } finally {
      setEditBusy(false);
    }
  }

  async function cancelTask(t: TaskEntry) {
    try {
      await invoke("cancel_task", { taskId: t.taskId });
      setMessage("已发出取消请求：本轮会在当前文件处理完后停止");
    } catch (e) {
      setMessage(`取消失败：${e}`);
    }
  }

  async function togglePaused(t: TaskEntry) {
    try {
      await invoke("set_task_paused", { taskId: t.taskId, paused: !t.paused });
      setMessage(t.paused ? "任务已恢复" : "任务已暂停（自动同步停止）");
      await refreshTasks();
    } catch (e) {
      setMessage(`切换暂停失败：${e}`);
    }
  }

  async function toggleAutoSync(t: TaskEntry) {
    const next = !t.autoSync;
    try {
      await invoke("set_task_auto_sync", { taskId: t.taskId, enabled: next });
      setMessage(next ? "已启用后台自动同步" : "已关闭后台自动同步");
      await refreshTasks();
    } catch (e) {
      setMessage(`切换自动同步失败：${e}`);
    }
  }

  async function deleteTask(t: TaskEntry, force = false) {
    // 不能用 window.confirm：dialog 插件把它 polyfill 成 async 函数，同步取值拿到的是
    // Promise（恒为真），确认框还没点就已经走进删除。必须用插件 confirm 并 await 结果。
    const ok = await confirm(
      `删除任务「${t.name}」？\n\n将移除：任务配置、本地同步索引、Keychain 中的口令与 S3 凭证。\n目的地里的备份数据会保留（不会删除），以后可重新创建任务继续使用。${force ? "\n\n注意：该任务可能仍在运行，正在进行的写入会持续到本轮结束。" : ""}`,
      { title: "删除任务", kind: "warning", okLabel: "删除", cancelLabel: "取消" },
    );
    if (!ok) return;
    try {
      await invoke("delete_task", { taskId: t.taskId, force });
      setForceDeleteId(null);
      setMessage(`任务「${t.name}」已删除；目的地数据保留`);
      await refreshTasks();
    } catch (e) {
      setMessage(`删除失败：${e}`);
      if (String(e).includes("强制删除")) setForceDeleteId(t.taskId);
    }
  }

  async function runGc(t: TaskEntry) {
    try {
      const s = await invoke<GcStats>("run_gc", { taskId: t.taskId, password: null });
      setMessage(
        `清理完成：现有快照 ${s.keptSnapshots}，本次标记快照 ${s.snapshotsMarked} / 孤儿块 ${s.blocksMarked}（已删除 ${s.snapshotsDeleted} / ${s.blocksDeleted}，宽限期 24h 内仅标记）`,
      );
      await refreshTasks();
    } catch (e) {
      setMessage(`清理失败：${e}`);
    }
  }

  async function exportDiagnostics() {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected !== "string") return;
    try {
      const out = await invoke<string>("export_diagnostics", { targetDir: selected });
      setMessage(`诊断包已导出：${out}`);
    } catch (e) {
      setMessage(`导出失败：${e}`);
    }
  }

  async function submit() {
    setBusy(true);
    setMessage("");
    try {
      const destination =
        destKind === "local"
          ? { kind: "local", path: destPath }
          : {
              kind: "s3",
              endpoint: s3Endpoint,
              region: s3Region,
              bucket: s3Bucket,
              prefix: s3Prefix,
              accessKey: s3AccessKey,
              secretKey: s3SecretKey,
            };
      const result = await invoke<{ taskId: string; warnings: string[] }>("create_task", {
        params: {
          name,
          sourcePath,
          destination,
          excludes: excludes.split("\n").map((s) => s.trim()).filter(Boolean),
          encryption,
          password: encryption ? password : null,
          rememberPassword,
          autoSync,
        },
      });
      setMessage(
        result.warnings.length > 0
          ? `任务创建成功。注意：${result.warnings.join("；")}`
          : "任务创建成功",
      );
      setS3AccessKey("");
      setS3SecretKey("");
      setName("");
      setPassword("");
      setView("list");
      await refreshTasks();
    } catch (e) {
      setMessage(`创建失败：${e}`);
    } finally {
      setBusy(false);
    }
  }

  function startSync(t: TaskEntry, pw?: string, keyfile?: string) {
    setRuntime((prev) => {
      const base = prev ?? {};
      return {
        ...base,
        [t.taskId]: { running: true, lastLine: "启动中…", lastResult: base[t.taskId]?.lastResult },
      };
    });
    invoke("sync_task", {
      taskId: t.taskId,
      password: pw || null,
      keyfilePath: keyfile || null,
    }).catch((e) => {
      setRuntime((prev) => ({
        ...(prev ?? {}),
        [t.taskId]: { running: false, lastLine: "", lastResult: `启动失败：${e}` },
      }));
    });
  }

  async function pickKeyfileForPrompt() {
    const selected = await open({ multiple: false });
    if (typeof selected === "string") setPromptKeyfile(selected);
  }

  async function openKeysPanel(t: TaskEntry) {
    setKeysPanel(t.taskId);
    setKeysMsg("");
    setOldPw("");
    setNewPw("");
    setNewPw2("");
    setKfPw("");
    try {
      setKeysInfo(await invoke<TaskKeysInfo>("task_keys_info", { taskId: t.taskId }));
    } catch (e) {
      setKeysMsg(`读取凭据状态失败：${e}`);
    }
  }

  async function submitChangePassword(t: TaskEntry) {
    if (newPw.length < 8) {
      setKeysMsg("新口令至少 8 个字符");
      return;
    }
    if (newPw !== newPw2) {
      setKeysMsg("两次输入的新口令不一致");
      return;
    }
    try {
      await invoke("change_password_task", {
        taskId: t.taskId,
        oldPassword: oldPw || null,
        keyfilePath: null,
        newPassword: newPw,
      });
      setKeysMsg("口令已变更。旧口令即刻失效；密钥文件凭据不受影响。");
      setOldPw("");
      setNewPw("");
      setNewPw2("");
      await refreshTasks();
    } catch (e) {
      setKeysMsg(`变更失败：${e}`);
    }
  }

  async function generateKeyfile(t: TaskEntry) {
    const target = await save({ defaultPath: `${t.name}-eversync.key` });
    if (typeof target !== "string") return;
    try {
      const saved = await invoke<string>("generate_task_keyfile", {
        taskId: t.taskId,
        password: kfPw || null,
        keyfilePath: null,
        saveTo: target,
      });
      setKfPw("");
      setKeysMsg(
        `密钥文件已生成：${saved}。请妥善保管——重新生成会使旧文件作废；口令与密钥文件全部丢失即永久无法恢复。`,
      );
      setKeysInfo(await invoke<TaskKeysInfo>("task_keys_info", { taskId: t.taskId }));
    } catch (e) {
      setKeysMsg(`生成失败：${e}`);
    }
  }

  async function openRestore(t: TaskEntry) {
    setRestoreTaskId(t.taskId);
    setRestoreMsg("");
    setSnapshots([]);
    setSelectedSnap("");
    setRestorePassword("");
    setRestoreKeyfile("");
    setAllowOverwrite(false);
    setDeletedFiles([]);
    setDeletedMsg("");
    try {
      const snaps = await invoke<SnapshotInfo[]>("list_task_snapshots", {
        taskId: t.taskId,
        password: null,
      });
      setSnapshots(snaps);
      if (snaps[0]) setSelectedSnap(snaps[0].objName);
    } catch (e) {
      // 加密任务需要口令——UI 展示口令输入后重试
      setRestoreMsg(`读取快照需解锁：${e}`);
    }
  }

  async function loadSnapshotsWithPassword(t: TaskEntry) {
    try {
      const snaps = await invoke<SnapshotInfo[]>("list_task_snapshots", {
        taskId: t.taskId,
        password: restorePassword || null,
        keyfilePath: restoreKeyfile || null,
      });
      setSnapshots(snaps);
      if (snaps[0]) setSelectedSnap(snaps[0].objName);
      setRestoreMsg("");
    } catch (e) {
      setRestoreMsg(`解锁失败：${e}`);
    }
  }

  async function pickRestoreTarget() {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") setRestoreTarget(selected);
  }

  async function runRestore(t: TaskEntry, prefixOverride?: string) {
    if (!selectedSnap || !restoreTarget.trim()) {
      setRestoreMsg("请选择快照与目标目录");
      return;
    }
    const prefix = (prefixOverride ?? restorePathPrefix).trim();
    setRestoreMsg(prefix ? `恢复中（仅 ${prefix}）…` : "恢复中…");
    try {
      await invoke("restore_task", {
        taskId: t.taskId,
        snapshotName: selectedSnap,
        targetDir: restoreTarget,
        overwrite: allowOverwrite,
        password: restorePassword || null,
        keyfilePath: restoreKeyfile || null,
        pathPrefix: prefix || null,
      });
      setRestoreMsg("恢复已启动，进度见任务行");
    } catch (e) {
      setRestoreMsg(`启动失败：${e}`);
    }
  }

  /// 列出选中快照中有、当前版本已删除的文件（FR-29）。
  async function loadDeleted(t: TaskEntry) {
    if (!selectedSnap) {
      setDeletedMsg("先选择一个快照");
      return;
    }
    setDeletedMsg("");
    setDeletedFiles([]);
    try {
      const list = await invoke<{ path: string; size: number }[]>("list_deleted_files", {
        taskId: t.taskId,
        snapshotName: selectedSnap,
        password: restorePassword || null,
        keyfilePath: restoreKeyfile || null,
      });
      setDeletedFiles(list);
      if (list.length === 0) setDeletedMsg("该快照与当前版本之间没有被删除的文件");
    } catch (e) {
      setDeletedMsg(`读取失败：${e}`);
    }
  }

  /// 任务显示状态（用户定义的语义）：
  /// 同步中 / 已完成 / 未启动（自动同步关闭）/ 暂停 / 错误 / 等待同步（已开但没跑过）
  function taskState(
    t: TaskEntry,
    rt?: TaskRuntime,
    locked: string[] = [],
  ): "syncing" | "done" | "not_started" | "paused" | "error" | "locked" {
    if (t.paused) return "paused";
    if (rt?.running) return "syncing";
    // 加密 + 自动同步开启 + 本进程未解锁（重启后常见）：自动同步不会跑，需要输一次口令
    if (locked.includes(t.taskId)) return "locked";
    if (rt?.lastResult?.startsWith("错误")) return "error";
    if (!t.autoSync) return "not_started";
    return rt?.lastResult ? "done" : "not_started";
  }

  /// 「未启动」→「启动同步」：开启自动同步并立即跑一轮（加密任务先要口令）
  async function onStartSync(t: TaskEntry) {
    try {
      await invoke("set_task_auto_sync", { taskId: t.taskId, enabled: true });
    } catch (e) {
      setMessage(`启动同步失败：${e}`);
      return;
    }
    await refreshTasks();
    if (t.encryption) {
      // 弹口令跑第一轮并建立内存解锁缓存，后续自动同步即可无人值守
      setMessage("已启用自动同步；请输入口令完成首轮同步");
      setPasswordPrompt(t.taskId);
      setPromptPassword("");
    } else {
      setMessage("已启用自动同步，正在开始首轮同步…");
    }
  }

  function onSyncClick(t: TaskEntry) {
    const rt = runtime?.[t.taskId];
    if (rt?.running) return;
    // 加密任务一律先要口令：留空则用系统钥匙串（记住口令的任务）；
    // 未签名构建的钥匙串授权弹窗经常被忽略，给用户「直接输入」的稳定通路。
    if (t.encryption) {
      setPasswordPrompt(t.taskId);
      setPromptPassword("");
      return;
    }
    startSync(t);
  }

  if (view === "create") {
    const destReady =
      destKind === "local"
        ? Boolean(destPath)
        : Boolean(s3Endpoint.trim() && s3Region.trim() && s3Bucket.trim() && s3AccessKey.trim() && s3SecretKey);
    const canSubmit =
      name.trim() && sourcePath && destReady && (!encryption || password.length >= 8);
    return (
      <div className="app">
        <header className="topbar">
          <div>
            <h1>新建同步任务</h1>
            <p className="subtitle">选择源目录，备份到本地磁盘或 S3 兼容存储</p>
          </div>
          <div className="topbar-actions">
            <button className="btn" onClick={() => setView("list")}>返回</button>
          </div>
        </header>

        {message && <div className="banner">{message}</div>}

        <section className="card form">
          <div className="field">
            <label>任务名称</label>
            <input value={name} onChange={(e) => setName(e.target.value)} placeholder="例如：工作文档备份" />
          </div>

          <div className="field">
            <label>源目录</label>
            <div className="row">
              <input value={sourcePath} onChange={(e) => setSourcePath(e.target.value)} placeholder="/path/to/source" />
              <button className="btn" onClick={() => pickDir("source")}>选择…</button>
            </div>
          </div>

          <div className="field">
            <label>目的地类型</label>
            <div className="segment">
              <label>
                <input type="radio" checked={destKind === "local"} onChange={() => setDestKind("local")} />
                本地目录
              </label>
              <label>
                <input
                  type="radio"
                  checked={destKind === "s3"}
                  onChange={() => {
                    setDestKind("s3");
                    if (!s3Endpoint.trim()) applyS3Provider(s3Provider);
                  }}
                />
                S3 兼容存储
              </label>
            </div>
          </div>

          {destKind === "local" ? (
            <div className="field">
              <label>目的地目录</label>
              <div className="row">
                <input value={destPath} onChange={(e) => setDestPath(e.target.value)} placeholder="/path/to/dest" />
                <button className="btn" onClick={() => pickDir("dest")}>选择…</button>
              </div>
            </div>
          ) : (
            <>
              <div className="field">
                <label>服务商</label>
                <select value={s3Provider} onChange={(e) => applyS3Provider(e.target.value)}>
                  {S3_PROVIDERS.map((p) => (
                    <option key={p.id} value={p.id}>
                      {p.label}
                    </option>
                  ))}
                </select>
                <span className="hint">
                  {S3_PROVIDERS.find((p) => p.id === s3Provider)?.hint ?? ""}
                </span>
              </div>
              <div className="field">
                <label>Endpoint</label>
                <input
                  value={s3Endpoint}
                  onChange={(e) => setS3Endpoint(e.target.value)}
                  placeholder="https://s3.us-east-1.amazonaws.com 或 https://oss-cn-hangzhou.aliyuncs.com"
                />
              </div>
              <div className="field">
                <label>Region</label>
                <input value={s3Region} onChange={(e) => setS3Region(e.target.value)} placeholder="us-east-1" />
              </div>
              <div className="field">
                <label>Bucket</label>
                <input value={s3Bucket} onChange={(e) => setS3Bucket(e.target.value)} placeholder="my-bucket" />
              </div>
              <div className="field">
                <label>前缀</label>
                <input value={s3Prefix} onChange={(e) => setS3Prefix(e.target.value)} placeholder="eversync" />
                <span className="hint">桶内任务隔离目录，可留空</span>
              </div>
              <div className="field">
                <label>Access Key ID</label>
                <input value={s3AccessKey} onChange={(e) => setS3AccessKey(e.target.value)} />
              </div>
              <div className="field">
                <label>Secret Access Key</label>
                <input type="password" value={s3SecretKey} onChange={(e) => setS3SecretKey(e.target.value)} />
                <span className="hint">只存系统 Keychain，不写入任何配置文件</span>
              </div>
            </>
          )}

          <div className="field">
            <label>排除规则</label>
            <textarea rows={3} value={excludes} onChange={(e) => setExcludes(e.target.value)} />
            <span className="hint">每行一条 glob，如 node_modules/</span>
          </div>

          <div className="field">
            <label>选项</label>
            <label className="switch">
              <input type="checkbox" checked={encryption} onChange={(e) => setEncryption(e.target.checked)} />
              端到端加密（运行期不可更改）
            </label>
            <label className="switch">
              <input type="checkbox" checked={autoSync} onChange={(e) => setAutoSync(e.target.checked)} />
              后台自动同步（源目录变化后自动触发）
            </label>
          </div>

          {encryption && (
            <div className="field">
              <label>口令</label>
              <input type="password" value={password} onChange={(e) => setPassword(e.target.value)} />
              <span className="hint">至少 8 字符。口令与密钥文件全部丢失后数据不可恢复。</span>
              <label className="switch">
                <input
                  type="checkbox"
                  checked={rememberPassword}
                  onChange={(e) => setRememberPassword(e.target.checked)}
                />
                记住口令（存入系统 Keychain）
              </label>
              {rememberPassword && (
                <span className="hint">
                  系统首次请求钥匙串授权时请选择「始终允许」；同一进程内只会请求一次。
                </span>
              )}
            </div>
          )}

          <div className="footer">
            <button className="btn primary" disabled={busy || !canSubmit} onClick={submit}>
              {busy ? "创建中…" : "创建任务"}
            </button>
            <button className="btn" onClick={() => setView("list")}>取消</button>
          </div>
        </section>
      </div>
    );
  }

  if (view === "import") {
    const canImport =
      Boolean(importPick) &&
      Boolean(importName.trim()) &&
      Boolean(importSource) &&
      (!importPick?.encrypted || importPassword.length > 0 || Boolean(importKeyfile));
    return (
      <div className="app">
        <header className="topbar">
          <div>
            <h1>导入已有备份</h1>
            <p className="subtitle">换机或重装后，从备份目录找回任务，再选择快照恢复</p>
          </div>
          <div className="topbar-actions">
            <button className="btn" onClick={() => setView("list")}>返回</button>
          </div>
        </header>

        {message && <div className="banner">{message}</div>}

        <section className="card form">
          <div className="field">
            <label>备份所在目录（目的地根）</label>
            <div className="row">
              <input
                value={importDest}
                onChange={(e) => setImportDest(e.target.value)}
                placeholder="/path/to/destination"
              />
              <button className="btn" onClick={() => void pickImportDir("dest")}>选择…</button>
              <button className="btn primary" disabled={importBusy} onClick={() => void scanImport()}>
                {importBusy ? "扫描中…" : "扫描"}
              </button>
            </div>
            <span className="hint">指向 EverSync 备份的根目录；任务在 eversync/ 子目录下</span>
          </div>

          {importMsg && <div className="banner">{importMsg}</div>}

          {importScan && importScan.skipped.length > 0 && (
            <div className="field">
              <label>已跳过（{importScan.skipped.length}）</label>
              {importScan.skipped.map(([name, reason]) => (
                <span className="hint" key={`${name}-${reason}`}>
                  {name}：{reason}
                </span>
              ))}
            </div>
          )}

          {importScan && importScan.candidates.length > 0 && (
            <div className="field">
              <label>发现的任务（{importScan.candidates.length}）</label>
              {importScan.candidates.map((c) => (
                <label className="switch" key={c.taskId}>
                  <input
                    type="radio"
                    checked={importPick?.taskId === c.taskId}
                    onChange={() => selectImportCandidate(c)}
                  />
                  {c.taskId.slice(0, 8)}… · {new Date(c.createdAt * 1000).toLocaleDateString()}
                  {c.encrypted ? " · 加密" : " · 未加密"} · {c.snapshotCount} 个版本
                  {c.hasHead ? "" : " · 从未完成同步"}
                </label>
              ))}
            </div>
          )}

          {importPick && (
            <>
              <div className="field">
                <label>任务名称</label>
                <input value={importName} onChange={(e) => setImportName(e.target.value)} />
                <span className="hint">备份里不存任务名称（避免泄露元信息），这里重新起名</span>
              </div>

              <div className="field">
                <label>源目录（本机路径）</label>
                <div className="row">
                  <input
                    value={importSource}
                    onChange={(e) => setImportSource(e.target.value)}
                    placeholder="/path/to/source"
                  />
                  <button className="btn" onClick={() => void pickImportDir("source")}>选择…</button>
                </div>
                <span className="hint">换机后路径通常不同，这里指定本机的备份来源目录</span>
              </div>

              <div className="field">
                <label>排除规则</label>
                <textarea
                  rows={3}
                  value={importExcludes}
                  onChange={(e) => setImportExcludes(e.target.value)}
                />
                <span className="hint">每行一条 glob，如 node_modules/</span>
              </div>

              <div className="field">
                <label>选项</label>
                <label className="switch">
                  <input
                    type="checkbox"
                    checked={importAutoSync}
                    onChange={(e) => setImportAutoSync(e.target.checked)}
                  />
                  导入后开启后台自动同步
                </label>
              </div>

              {importPick.encrypted && (
                <div className="field">
                  <label>解锁凭据</label>
                  <input
                    type="password"
                    value={importPassword}
                    onChange={(e) => setImportPassword(e.target.value)}
                    placeholder="口令（与密钥文件二选一）"
                  />
                  <div className="row">
                    <input
                      value={importKeyfile}
                      onChange={(e) => setImportKeyfile(e.target.value)}
                      placeholder="密钥文件路径"
                    />
                    <button className="btn" onClick={() => void pickImportKeyfile()}>选择…</button>
                  </div>
                  <span className="hint">口令与密钥文件是恢复数据的唯一凭据；导入时会先校验</span>
                  <label className="switch">
                    <input
                      type="checkbox"
                      checked={importRemember}
                      onChange={(e) => setImportRemember(e.target.checked)}
                    />
                    记住口令（存入系统 Keychain；密钥文件不支持记住）
                  </label>
                </div>
              )}

              <div className="footer">
                <button
                  className="btn primary"
                  disabled={importBusy || !canImport}
                  onClick={() => void submitImport()}
                >
                  {importBusy ? "导入中…" : "导入任务"}
                </button>
                <button className="btn" onClick={() => setView("list")}>取消</button>
              </div>
            </>
          )}
        </section>
      </div>
    );
  }

  return (
    <div className="app">
      <header className="topbar">
        <div>
          <h1>EverSync</h1>
          <p className="subtitle">端到端加密同步 · 本地目录与 S3 兼容存储</p>
        </div>
        <div className="topbar-actions">
          <label className="switch">
            <input type="checkbox" checked={autoStart} onChange={() => void toggleAutoStart()} />
            开机自启
          </label>
          <button className="btn" onClick={() => void exportDiagnostics()}>导出诊断</button>
          <button className="btn" onClick={() => void refreshTasks()}>刷新</button>
          <button
            className="btn"
            onClick={() => {
              setMessage("");
              setImportMsg("");
              setImportScan(null);
              setImportPick(null);
              setView("import");
            }}
          >
            导入备份
          </button>
          <button
            className="btn primary"
            onClick={() => {
              setMessage("");
              void refreshTasks();
              setView("create");
            }}
          >
            新建任务
          </button>
        </div>
      </header>

      {message && <div className="banner">{message}</div>}

      {lockedIds.length > 0 && (
        <div className="banner">
          以下加密任务已开启自动同步，但需要先输入口令解锁（本进程内只需一次，之后全自动）：
          {tasks
            .filter((t) => lockedIds.includes(t.taskId))
            .map((t) => (
              <div className="locked-row" key={t.taskId}>
                <span>{t.name}</span>
                <button
                  className="btn sm primary"
                  onClick={() => {
                    setPasswordPrompt(t.taskId);
                    setPromptPassword("");
                  }}
                >
                  输入口令解锁
                </button>
              </div>
            ))}
        </div>
      )}

      {tasks.length === 0 ? (
        <div className="empty">
          <p>还没有任务</p>
          <p className="muted">点右上角「新建任务」，开始你的第一条加密备份。</p>
        </div>
      ) : (
        <div className="task-list">
          {tasks.map((t) => {
            const rt = runtime?.[t.taskId];
            return (
              <section className="card" key={t.taskId}>
                <div className="card-head">
                  <div className="card-title">
                    <h2>{t.name}</h2>
                    <div className="badges">
                      {(() => {
                        switch (taskState(t, rt, lockedIds)) {
                          case "syncing":
                            return <span className="badge info">同步中</span>;
                          case "done":
                            return <span className="badge ok">已完成</span>;
                          case "not_started":
                            return <span className="badge">未启动</span>;
                          case "locked":
                            return <span className="badge warn">待解锁</span>;
                          case "paused":
                            return <span className="badge warn">暂停</span>;
                          case "error":
                            return <span className="badge err">错误</span>;
                        }
                      })()}
                      {t.encryption && <span className="badge">加密</span>}
                      {t.passwordInKeychain && <span className="badge">Keychain</span>}
                    </div>
                  </div>
                  <div className="actions">
                    {(() => {
                      const s = taskState(t, rt, lockedIds);
                      if (s === "locked") {
                        return (
                          <button
                            className="btn primary sm"
                            onClick={() => {
                              setPasswordPrompt(t.taskId);
                              setPromptPassword("");
                            }}
                          >
                            解锁并同步
                          </button>
                        );
                      }
                      if (s === "syncing") {
                        return (
                          <button className="btn primary sm" disabled>
                            同步中…
                          </button>
                        );
                      }
                      if (s === "not_started") {
                        return (
                          <button className="btn primary sm" onClick={() => void onStartSync(t)}>
                            启动同步
                          </button>
                        );
                      }
                      if (s === "paused") {
                        return (
                          <button className="btn primary sm" onClick={() => void togglePaused(t)}>
                            恢复运行
                          </button>
                        );
                      }
                      return (
                        <button className="btn primary sm" onClick={() => onSyncClick(t)}>
                          立即同步
                        </button>
                      );
                    })()}
                    <button className="btn sm" disabled={rt?.running} onClick={() => void openRestore(t)}>
                      恢复
                    </button>
                    {!["paused", "not_started", "locked"].includes(taskState(t, rt, lockedIds)) && (
                      <button className="btn sm" disabled={rt?.running} onClick={() => void togglePaused(t)}>
                        暂停
                      </button>
                    )}
                    {rt?.running && (
                      <button className="btn sm danger" onClick={() => void cancelTask(t)}>
                        取消
                      </button>
                    )}
                    <button className="btn sm" disabled={rt?.running} onClick={() => void runGc(t)}>
                      清理旧快照
                    </button>
                    <button className="btn sm" onClick={() => void toggleHistory(t)}>
                      {historyTaskId === t.taskId ? "收起历史" : "同步历史"}
                    </button>
                    <button className="btn sm" onClick={() => openRetention(t)}>
                      {retentionTaskId === t.taskId ? "收起保留策略" : "保留策略"}
                    </button>
                    <button className="btn sm" onClick={() => openEdit(t)}>
                      {editTaskId === t.taskId ? "收起编辑" : "编辑"}
                    </button>
                    {t.encryption && (
                      <button className="btn sm" onClick={() => void openKeysPanel(t)}>
                        密钥管理
                      </button>
                    )}
                    <button className="btn sm danger" onClick={() => void deleteTask(t)}>
                      删除
                    </button>
                  </div>
                </div>

                <dl className="meta">
                  <div>
                    <dt>源</dt>
                    <dd title={t.sourcePath}>{t.sourcePath}</dd>
                  </div>
                  <div>
                    <dt>目的地</dt>
                    <dd title={destinationLabel(t.destination)}>{destinationLabel(t.destination)}</dd>
                  </div>
                </dl>

                {t.destination.kind === "local" && (
                  <p className="hint">
                    云客户端（OneDrive / iCloud 等）的上传由其自行完成：跨机恢复前请先确认客户端已同步完成。
                  </p>
                )}

                <label className="switch">
                  <input type="checkbox" checked={t.autoSync} onChange={() => void toggleAutoSync(t)} />
                  自动同步（文件变化后自动触发）
                </label>

                {(rt?.lastLine || rt?.lastResult || (rt?.recent?.length ?? 0) > 0 || (rt?.failed?.length ?? 0) > 0) && (
                  <div className="progress">
                    {typeof rt?.totalFiles === "number" && rt.totalFiles > 0 &&
                      (() => {
                        const doneBytes = rt.doneBytes ?? 0;
                        // 速率用「本轮已处理字节 / 从扫描完成到现在的秒数」；剩余量按同一速率推算
                        const elapsed = rt.startedAt
                          ? Math.max(0.001, (Date.now() - rt.startedAt) / 1000)
                          : 0;
                        const rate = elapsed > 0 ? doneBytes / elapsed : 0;
                        const remain =
                          rate > 0 && rt.totalBytes
                            ? Math.max(0, (rt.totalBytes - doneBytes) / rate)
                            : 0;
                        return (
                          <div className="progress-head">
                            <span>
                              已完成 {rt.doneFiles ?? 0} / {rt.totalFiles}
                              {rt.totalBytes
                                ? ` · ${fmtBytes(doneBytes)} / ${fmtBytes(rt.totalBytes)}`
                                : ""}
                            </span>
                            <div className="bar">
                              <div
                                className="bar-fill"
                                style={{
                                  width: `${Math.min(100, Math.round(((rt.doneFiles ?? 0) / rt.totalFiles) * 100))}%`,
                                }}
                              />
                            </div>
                            {rate > 0 && (
                              <span className="hint">
                                {fmtBytes(rate)}/s{remain > 0 ? ` · 剩余约 ${fmtDuration(remain)}` : ""}
                              </span>
                            )}
                          </div>
                        );
                      })()}
                    {rt?.lastLine && <p className="mono">{rt.lastLine}</p>}
                    {rt?.failed && rt.failed.length > 0 && (
                      <details className="details">
                        <summary>失败 {rt.failed.length} 个文件（点开看原因）</summary>
                        <ul className="failed-list">
                          {rt.failed.slice(0, 20).map(([rel, reason], i) => (
                            <li key={`${rel}-${i}`}>
                              {rel}：{reason}
                            </li>
                          ))}
                        </ul>
                        {rt.failed.length > 20 && (
                          <p className="hint">仅显示前 20 条，共 {rt.failed.length} 条</p>
                        )}
                      </details>
                    )}
                    {rt?.recent && rt.recent.length > 0 && (
                      <details className="details">
                        <summary>同步明细（最近 {rt.recent.length} 个文件）</summary>
                        <ul className="recent">
                          {rt.recent.map((f, i) => (
                            <li key={`${f}-${i}`}>{f}</li>
                          ))}
                        </ul>
                      </details>
                    )}
                    {rt?.lastResult && <p className="result">{rt.lastResult}</p>}
                  </div>
                )}

                {historyTaskId === t.taskId && (
                  <div className="progress">
                    {historyMsg && <p className="hint">{historyMsg}</p>}
                    {!historyMsg && historyRows.length === 0 && (
                      <p className="hint">还没有同步记录（完成一轮后出现）</p>
                    )}
                    {historyRows.map((h, i) => (
                      <p className="mono" key={`${h.at}-${i}`}>
                        {new Date(h.at * 1000).toLocaleString()} · 扫描 {h.scannedFiles} · 变更{" "}
                        {h.changedFiles} · 未变 {h.unchangedFiles} · 上传 {h.uploadedBlocks} 块{" "}
                        {fmtBytes(h.uploadedBytes)}
                        {h.failedCount > 0 ? ` · 失败 ${h.failedCount}` : ""}
                      </p>
                    ))}
                  </div>
                )}

                {retentionTaskId === t.taskId && (
                  <div className="progress">
                    <div className="segment">
                      <label>
                        <input
                          type="radio"
                          checked={retentionKind === "count"}
                          onChange={() => setRetentionKind("count")}
                        />
                        保留最近 N 个
                      </label>
                      <label>
                        <input
                          type="radio"
                          checked={retentionKind === "days"}
                          onChange={() => setRetentionKind("days")}
                        />
                        保留最近 N 天
                      </label>
                      <label>
                        <input
                          type="radio"
                          checked={retentionKind === "unlimited"}
                          onChange={() => setRetentionKind("unlimited")}
                        />
                        不自动清理
                      </label>
                    </div>
                    {retentionKind !== "unlimited" && (
                      <div className="row">
                        <input
                          value={retentionValue}
                          onChange={(e) => setRetentionValue(e.target.value)}
                          placeholder={retentionKind === "count" ? "30" : "7"}
                        />
                        <span className="hint">{retentionKind === "count" ? "个快照" : "天"}</span>
                      </div>
                    )}
                    <p className="hint">
                      当前：{retentionLabel(t.retention)}；当前快照永不淘汰；清理为两阶段（标记后 24h 再删）
                    </p>
                    <div className="row">
                      <button className="btn sm primary" onClick={() => void saveRetention(t)}>
                        保存
                      </button>
                      {retentionMsg && <span className="hint">{retentionMsg}</span>}
                    </div>
                  </div>
                )}

                {editTaskId === t.taskId && (
                  <div className="panel">
                    <h3>编辑任务</h3>
                    <div className="field">
                      <label>任务名称</label>
                      <input value={editName} onChange={(e) => setEditName(e.target.value)} />
                    </div>
                    <div className="field">
                      <label>源目录</label>
                      <div className="row">
                        <input
                          value={editSource}
                          onChange={(e) => setEditSource(e.target.value)}
                          placeholder="/path/to/source"
                        />
                        <button className="btn sm" onClick={() => void pickEditSource()}>
                          选择…
                        </button>
                      </div>
                    </div>
                    <div className="field">
                      <label>排除规则</label>
                      <textarea
                        rows={3}
                        value={editExcludes}
                        onChange={(e) => setEditExcludes(e.target.value)}
                      />
                      <span className="hint">每行一条 glob，如 node_modules/</span>
                    </div>
                    <p className="hint">
                      目的地与加密开关不可改：变更目的地等价于重新全量上传，切换加密等价于新建任务。
                    </p>
                    <div className="panel-actions">
                      <button className="btn primary sm" disabled={editBusy} onClick={() => void saveEdit(t)}>
                        {editBusy ? "保存中…" : "保存"}
                      </button>
                      <button className="btn sm" onClick={() => setEditTaskId(null)}>关闭</button>
                    </div>
                    {editMsg && <p className="note">{editMsg}</p>}
                  </div>
                )}

                {forceDeleteId === t.taskId && (
                  <div className="banner">
                    该任务处于「同步中」状态无法直接删除。
                    <button className="btn sm danger" onClick={() => void deleteTask(t, true)}>
                      强制删除
                    </button>
                  </div>
                )}

                {restoreTaskId === t.taskId && (
                  <div className="panel">
                    <h3>恢复到本地目录</h3>
                    {t.encryption && (
                      <>
                        <div className="row">
                          <input
                            type="password"
                            value={restorePassword}
                            onChange={(e) => setRestorePassword(e.target.value)}
                            placeholder={t.passwordInKeychain ? "口令已存 Keychain，可留空" : "输入任务口令"}
                          />
                          <button className="btn sm" onClick={() => void loadSnapshotsWithPassword(t)}>
                            解锁并刷新
                          </button>
                        </div>
                        <div className="row">
                          <input
                            value={restoreKeyfile}
                            onChange={(e) => setRestoreKeyfile(e.target.value)}
                            placeholder="或密钥文件路径"
                          />
                        </div>
                      </>
                    )}
                    {snapshots.length > 0 ? (
                      <div className="field">
                        <label>快照（最新在前）</label>
                        <select
                          value={selectedSnap}
                          onChange={(e) => {
                            setSelectedSnap(e.target.value);
                            setDeletedFiles([]);
                            setDeletedMsg("");
                          }}
                        >
                          {snapshots.map((s) => (
                            <option key={s.objName} value={s.objName}>
                              {new Date(s.createdAt * 1000).toLocaleString()} · {s.fileCount} 个文件
                            </option>
                          ))}
                        </select>
                      </div>
                    ) : (
                      <p className="note">尚无可列快照{t.encryption ? "（或需解锁）" : ""}</p>
                    )}
                    <div className="row">
                      <input
                        value={restoreTarget}
                        onChange={(e) => setRestoreTarget(e.target.value)}
                        placeholder="恢复目标目录（须为空目录）"
                      />
                      <button className="btn sm" onClick={() => void pickRestoreTarget()}>
                        选择…
                      </button>
                    </div>
                    <div className="row">
                      <input
                        value={restorePathPrefix}
                        onChange={(e) => setRestorePathPrefix(e.target.value)}
                        placeholder="只恢复某个子目录或单个文件（可选，留空 = 全部）"
                      />
                    </div>
                    <div className="row">
                      <button className="btn sm" onClick={() => void loadDeleted(t)}>
                        查看该快照中被删除的文件
                      </button>
                    </div>
                    {deletedMsg && <p className="note">{deletedMsg}</p>}
                    {deletedFiles.length > 0 && (
                      <div>
                        <p className="note">
                          该快照中存在、当前版本已删除（{deletedFiles.length}）：恢复到上面填的目标目录
                        </p>
                        {deletedFiles.map((f) => (
                          <div className="row" key={f.path}>
                            <span className="mono">{f.path}</span>
                            <span className="hint">{fmtBytes(f.size)}</span>
                            <button
                              className="btn sm"
                              disabled={rt?.running}
                              onClick={() => void runRestore(t, f.path)}
                            >
                              恢复此文件
                            </button>
                          </div>
                        ))}
                      </div>
                    )}
                    <label className="switch">
                      <input
                        type="checkbox"
                        checked={allowOverwrite}
                        onChange={(e) => setAllowOverwrite(e.target.checked)}
                      />
                      允许写入非空目录（同名文件将被覆盖）
                    </label>
                    <div className="panel-actions">
                      <button className="btn primary sm" disabled={rt?.running} onClick={() => void runRestore(t)}>
                        开始恢复
                      </button>
                      <button className="btn sm" onClick={() => setRestoreTaskId(null)}>
                        关闭
                      </button>
                    </div>
                    {restoreMsg && <p className="note">{restoreMsg}</p>}
                  </div>
                )}

                {keysPanel === t.taskId && (
                  <div className="panel">
                    <h3>密钥管理</h3>
                    {keysInfo && (
                      <p className="note">
                        凭据状态：{keysInfo.hasPassword ? "已配置口令" : "无口令"}
                        {keysInfo.hasKeyfile ? " · 已配置密钥文件" : ""}
                        {keysInfo.passwordInKeychain ? " · 口令已存 Keychain" : ""}
                      </p>
                    )}
                    <p className="danger">
                      口令与密钥文件是恢复数据的唯一凭据。两者全部丢失（或文件损坏）后，数据将
                      <strong>永久无法恢复</strong>——EverSync 不托管任何副本。
                    </p>
                    <fieldset>
                      <legend>变更口令</legend>
                      <div className="row">
                        <input
                          type="password"
                          value={oldPw}
                          onChange={(e) => setOldPw(e.target.value)}
                          placeholder="当前口令（已存 Keychain 可留空）"
                        />
                        <input
                          type="password"
                          value={newPw}
                          onChange={(e) => setNewPw(e.target.value)}
                          placeholder="新口令（至少 8 字符）"
                        />
                        <input
                          type="password"
                          value={newPw2}
                          onChange={(e) => setNewPw2(e.target.value)}
                          placeholder="确认新口令"
                        />
                        <button className="btn sm" onClick={() => void submitChangePassword(t)}>
                          变更
                        </button>
                      </div>
                    </fieldset>
                    <fieldset>
                      <legend>密钥文件</legend>
                      <p className="note">
                        生成新的密钥文件并保存到安全位置（如密码管理器附件、加密 U 盘）。重新生成会使旧文件作废。
                      </p>
                      <div className="row">
                        <input
                          type="password"
                          value={kfPw}
                          onChange={(e) => setKfPw(e.target.value)}
                          placeholder="当前口令（已存 Keychain 可留空）"
                        />
                        <button className="btn sm" onClick={() => void generateKeyfile(t)}>
                          生成密钥文件…
                        </button>
                      </div>
                    </fieldset>
                    {keysMsg && <p className="note">{keysMsg}</p>}
                    <div className="panel-actions">
                      <button className="btn sm" onClick={() => setKeysPanel(null)}>关闭</button>
                    </div>
                  </div>
                )}

                {passwordPrompt === t.taskId && (
                  <div className="panel">
                    <h3>解锁并同步</h3>
                    <div className="row">
                      <input
                        type="password"
                        value={promptPassword}
                        onChange={(e) => setPromptPassword(e.target.value)}
                        placeholder="任务口令（已存 Keychain 可留空）"
                      />
                      <input
                        value={promptKeyfile}
                        onChange={(e) => setPromptKeyfile(e.target.value)}
                        placeholder="或密钥文件路径"
                      />
                      <button className="btn sm" onClick={() => void pickKeyfileForPrompt()}>
                        选择…
                      </button>
                    </div>
                    <div className="panel-actions">
                      <button
                        className="btn primary sm"
                        onClick={() => {
                          startSync(t, promptPassword, promptKeyfile);
                          setPasswordPrompt(null);
                          setPromptKeyfile("");
                        }}
                      >
                        解锁并同步
                      </button>
                      <button className="btn sm" onClick={() => setPasswordPrompt(null)}>取消</button>
                    </div>
                  </div>
                )}
              </section>
            );
          })}
        </div>
      )}
    </div>
  );
}
