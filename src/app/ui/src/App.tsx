import { useEffect, useRef, useState } from "react";
import { confirm, open, save } from "@tauri-apps/plugin-dialog";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  isEnabled as autostartIsEnabled,
  enable as autostartEnable,
  disable as autostartDisable,
} from "@tauri-apps/plugin-autostart";
import { Banner, Button, Field, Segment, Stamp, StatLine, SwitchRow } from "./ui/controls";
import type { Stat } from "./ui/controls";
import {
  destinationLabel,
  fmtBytes,
  fmtDateTime,
  fmtDuration,
  retentionLabel,
  taskState,
} from "./ui/format";
import type { TaskState } from "./ui/format";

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

/** 把前端侧的通道状态写进后端日志：webview 无法直接写盘，排查只能靠这条回传。 */
function uiLog(message: string) {
  void invoke("ui_log", { message }).catch(() => {});
}

/** 超过这个文件数就提示改用对象存储（FR-16）：大量小文件在本地/云盘目录下开销高。 */
const MANY_FILES_THRESHOLD = 50_000;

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
  /** 是否至少跑过一轮（决定「已完成 / 未启动」）。 */
  hasRun?: boolean;
  /** 上一轮同步的账目数字（扫描 / 变更 / 未变 / 上传块）。 */
  lastStats?: Stat[];
  /** 上一轮的附加提示（如文件数过多）。 */
  lastHint?: string;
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

  // 新建表单的首个无效字段焦点（提交失败时把键盘带回现场）
  const nameRef = useRef<HTMLInputElement>(null);
  const sourceRef = useRef<HTMLInputElement>(null);
  const destRef = useRef<HTMLInputElement>(null);
  const s3EndpointRef = useRef<HTMLInputElement>(null);
  const s3BucketRef = useRef<HTMLInputElement>(null);
  const s3KeyRef = useRef<HTMLInputElement>(null);
  const passwordRef = useRef<HTMLInputElement>(null);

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
  /** 「更多」块展开的任务（块级菜单，不撑开动作行）。 */
  const [menuTaskId, setMenuTaskId] = useState<string | null>(null);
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
                lastStats: undefined,
                lastHint: undefined,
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
                lastStats: undefined,
                lastHint: undefined,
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
            const stats: Stat[] = [
              { label: "扫描", value: String(s.scannedFiles) },
              { label: "变更", value: String(s.changedFiles) },
              { label: "未变", value: String(s.unchangedFiles) },
              { label: "上传块", value: String(s.uploadedBlocks) },
            ];
            if (s.failed.length > 0) {
              stats.push({ label: "失败", value: String(s.failed.length), tone: "err" });
            }
            return {
              ...base,
              [ev.taskId]: {
                running: false,
                lastLine: "",
                // 完成后保留本轮最近文件，方便回看「同步了哪些」
                recent: cur.recent,
                lastResult: undefined,
                hasRun: true,
                lastStats: stats,
                lastHint:
                  s.scannedFiles > MANY_FILES_THRESHOLD
                    ? "文件数较多，建议改用对象存储。"
                    : undefined,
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
                hasRun: true,
                lastStats: undefined,
                lastHint: undefined,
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
            const parts: string[] = [];
            if (s.cancelled) parts.push("已取消");
            parts.push(`恢复 ${s.restored}/${s.totalFiles} 个文件，校验通过 ${s.verified} 个`);
            if (s.mismatched.length > 0) parts.push(`内容不符 ${s.mismatched.length} 个`);
            if (s.failed.length > 0) parts.push(`失败 ${s.failed.length} 个`);
            return {
              ...base,
              [ev.taskId]: {
                running: false,
                lastLine: "",
                lastResult: parts.join("；"),
                hasRun: true,
                lastStats: undefined,
                lastHint: undefined,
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
                const stats: Stat[] | undefined = s.stats
                  ? [
                      { label: "扫描", value: String(s.stats.scannedFiles) },
                      { label: "变更", value: String(s.stats.changedFiles) },
                      { label: "未变", value: String(s.stats.unchangedFiles) },
                      { label: "上传块", value: String(s.stats.uploadedBlocks) },
                      ...(s.stats.failed.length > 0
                        ? [{ label: "失败", value: String(s.stats.failed.length), tone: "err" as const }]
                        : []),
                    ]
                  : undefined;
                next[s.taskId] = s.stats
                  ? {
                      ...cur,
                      running: false,
                      lastLine: "",
                      lastResult: undefined,
                      hasRun: true,
                      lastStats: stats,
                      lastHint: undefined,
                      failed: s.stats.failed,
                    }
                  : {
                      ...cur,
                      running: false,
                      lastLine: "",
                      lastResult: s.message || cur.lastResult,
                      failed: cur.failed,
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
      setMessage(`读取任务列表失败：${e}。确认应用已启动后点「刷新」重试。`);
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
    if (!name.trim()) {
      setMessage("先填写任务名称，再创建。");
      nameRef.current?.focus();
      return;
    }
    if (!sourcePath) {
      setMessage("先选择要备份的源目录。");
      sourceRef.current?.focus();
      return;
    }
    if (destKind === "local" && !destPath) {
      setMessage("先选择目的地目录。");
      destRef.current?.focus();
      return;
    }
    if (destKind === "s3" && !(s3Endpoint.trim() && s3Region.trim() && s3Bucket.trim() && s3AccessKey.trim() && s3SecretKey)) {
      setMessage("先补全 S3 的 endpoint、region、bucket 与访问密钥。");
      (s3Endpoint.trim() ? s3KeyRef : s3EndpointRef).current?.focus();
      return;
    }
    if (encryption && password.length < 8) {
      setMessage("口令至少 8 个字符。");
      passwordRef.current?.focus();
      return;
    }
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

  function messageTone(text: string) {
    return /失败|错误/.test(text) ? ("alert" as const) : ("info" as const);
  }

  function stateStamp(state: TaskState) {
    switch (state) {
      case "syncing":
        return <Stamp tone="sync">同步中</Stamp>;
      case "done":
        return <Stamp tone="done">已完成</Stamp>;
      case "locked":
        return <Stamp tone="lock">待解锁</Stamp>;
      case "paused":
        return <Stamp tone="pause">暂停</Stamp>;
      case "error":
        return <Stamp tone="err">错误</Stamp>;
      default:
        return <Stamp>未启动</Stamp>;
    }
  }

  if (view === "create") {
    const destReady =
      destKind === "local"
        ? Boolean(destPath)
        : Boolean(s3Endpoint.trim() && s3Region.trim() && s3Bucket.trim() && s3AccessKey.trim() && s3SecretKey);
    const canSubmit = Boolean(
      name.trim() && sourcePath && destReady && (!encryption || password.length >= 8),
    );
    return (
      <div className="app">
        <a className="skip" href="#main">跳到主内容</a>
        <header className="masthead">
          <div className="brand">
            <p className="wordmark">EverSync</p>
            <h1>新建同步任务</h1>
            <p className="subtitle">选择一个源目录，持续备份到本地磁盘或 S3 兼容存储。</p>
          </div>
          <div className="masthead-actions">
            <Button onClick={() => { setView("list"); void refreshTasks(); }}>返回任务列表</Button>
          </div>
        </header>

        <main className="sheet" id="main" tabIndex={-1}>
          <form
            onSubmit={(e) => {
              e.preventDefault();
              if (!busy) void submit();
            }}
          >
            <section className="form-section" aria-labelledby="sec-source">
              <h2 id="sec-source">源与去向</h2>
              <Field id="task-name" label="任务名称" hint="列表里用它识别这条备份。">
                <input
                  id="task-name"
                  ref={nameRef}
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder="例如：工作文档备份"
                  autoComplete="off"
                />
              </Field>

              <Field id="source-path" label="源目录">
                <div className="row">
                  <input
                    id="source-path"
                    ref={sourceRef}
                    value={sourcePath}
                    onChange={(e) => setSourcePath(e.target.value)}
                    placeholder="/Users/…/Documents"
                    autoComplete="off"
                    spellCheck={false}
                  />
                  <Button onClick={() => void pickDir("source")}>选择…</Button>
                </div>
              </Field>

              <div className="field">
                <span className="field-label" id="dest-kind-label">目的地类型</span>
                <Segment
                  label="目的地类型"
                  value={destKind}
                  onChange={(v) => {
                    setDestKind(v);
                    if (v === "s3" && !s3Endpoint.trim()) applyS3Provider(s3Provider);
                  }}
                  options={[
                    { value: "local", label: "本地目录" },
                    { value: "s3", label: "S3 兼容存储" },
                  ]}
                />
              </div>

              {destKind === "local" ? (
                <Field
                  id="dest-path"
                  label="目的地目录"
                  hint="可以是 OneDrive / iCloud 等云客户端同步目录；上传由客户端完成。"
                >
                  <div className="row">
                    <input
                      id="dest-path"
                      ref={destRef}
                      value={destPath}
                      onChange={(e) => setDestPath(e.target.value)}
                      placeholder="/Users/…/Backups/EverSync"
                      autoComplete="off"
                      spellCheck={false}
                    />
                    <Button onClick={() => void pickDir("dest")}>选择…</Button>
                  </div>
                </Field>
              ) : (
                <>
                  <Field
                    id="s3-provider"
                    label="服务商"
                    hint={S3_PROVIDERS.find((p) => p.id === s3Provider)?.hint}
                  >
                    <select id="s3-provider" value={s3Provider} onChange={(e) => applyS3Provider(e.target.value)}>
                      {S3_PROVIDERS.map((p) => (
                        <option key={p.id} value={p.id}>{p.label}</option>
                      ))}
                    </select>
                  </Field>
                  <div className="grid-2">
                    <Field id="s3-endpoint" label="Endpoint">
                      <input
                        id="s3-endpoint"
                        ref={s3EndpointRef}
                        value={s3Endpoint}
                        onChange={(e) => setS3Endpoint(e.target.value)}
                        placeholder="https://s3.us-east-1.amazonaws.com"
                        autoComplete="off"
                        spellCheck={false}
                      />
                    </Field>
                    <Field id="s3-region" label="Region">
                      <input
                        id="s3-region"
                        value={s3Region}
                        onChange={(e) => setS3Region(e.target.value)}
                        placeholder="us-east-1"
                        autoComplete="off"
                        spellCheck={false}
                      />
                    </Field>
                    <Field id="s3-bucket" label="Bucket">
                      <input
                        id="s3-bucket"
                        ref={s3BucketRef}
                        value={s3Bucket}
                        onChange={(e) => setS3Bucket(e.target.value)}
                        placeholder="my-bucket"
                        autoComplete="off"
                        spellCheck={false}
                      />
                    </Field>
                    <Field id="s3-prefix" label="前缀" hint="桶内的任务隔离目录，可留空。">
                      <input
                        id="s3-prefix"
                        value={s3Prefix}
                        onChange={(e) => setS3Prefix(e.target.value)}
                        placeholder="eversync"
                        autoComplete="off"
                        spellCheck={false}
                      />
                    </Field>
                  </div>
                  <div className="grid-2">
                    <Field id="s3-access-key" label="Access Key ID">
                      <input
                        id="s3-access-key"
                        ref={s3KeyRef}
                        value={s3AccessKey}
                        onChange={(e) => setS3AccessKey(e.target.value)}
                        autoComplete="off"
                        spellCheck={false}
                      />
                    </Field>
                    <Field id="s3-secret-key" label="Secret Access Key" hint="只存入系统钥匙串，不写入配置文件。">
                      <input
                        id="s3-secret-key"
                        type="password"
                        value={s3SecretKey}
                        onChange={(e) => setS3SecretKey(e.target.value)}
                        autoComplete="off"
                        spellCheck={false}
                      />
                    </Field>
                  </div>
                </>
              )}
            </section>

            <section className="form-section" aria-labelledby="sec-policy">
              <h2 id="sec-policy">策略</h2>
              <Field id="excludes" label="排除规则" hint="每行一条 glob，例如 node_modules/、*.tmp。">
                <textarea
                  id="excludes"
                  rows={3}
                  value={excludes}
                  onChange={(e) => setExcludes(e.target.value)}
                  spellCheck={false}
                />
              </Field>
              <div className="switches">
                <SwitchRow checked={autoSync} onChange={setAutoSync}>
                  后台自动同步：目录变化后自动触发
                </SwitchRow>
                <SwitchRow checked={encryption} onChange={setEncryption}>
                  端到端加密：创建后不可更改
                </SwitchRow>
              </div>
            </section>

            <section className="form-section" aria-labelledby="sec-cred">
              <h2 id="sec-cred">凭据</h2>
              {encryption ? (
                <>
                  <Field
                    id="task-password"
                    label="口令"
                    hint="至少 8 个字符。口令与密钥文件全部丢失后，数据无法恢复——EverSync 不托管副本。"
                  >
                    <input
                      id="task-password"
                      ref={passwordRef}
                      type="password"
                      autoComplete="new-password"
                      value={password}
                      onChange={(e) => setPassword(e.target.value)}
                    />
                  </Field>
                  <SwitchRow checked={rememberPassword} onChange={setRememberPassword}>
                    {rememberPassword
                      ? "记住口令，存入系统钥匙串；首次授权请选「始终允许」，同一进程内只请求一次。"
                      : "记住口令，存入系统钥匙串"}
                  </SwitchRow>
                </>
              ) : (
                <p className="hint">未加密任务直接写入目的地，不需要凭据；加密开关创建后不可更改。</p>
              )}
            </section>

            <div className="form-actions">
              <Button type="submit" variant="primary" disabled={busy || !canSubmit}>
                {busy ? "创建中…" : "创建任务"}
              </Button>
              <Button onClick={() => { setView("list"); void refreshTasks(); }}>取消</Button>
            </div>
          </form>
        </main>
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
        <a className="skip" href="#main">跳到主内容</a>
        <header className="masthead">
          <div className="brand">
            <p className="wordmark">EverSync</p>
            <h1>导入已有备份</h1>
            <p className="subtitle">换机或重装后，从备份目录找回任务，再选择快照恢复。</p>
          </div>
          <div className="masthead-actions">
            <Button onClick={() => { setView("list"); void refreshTasks(); }}>返回任务列表</Button>
          </div>
        </header>

        <main className="sheet" id="main" tabIndex={-1}>
          {message && <Banner tone={messageTone(message)}>{message}</Banner>}

          <section className="form-section" aria-labelledby="sec-import-dest">
            <h2 id="sec-import-dest">备份来源</h2>
            <Field
              id="import-dest"
              label="备份所在目录（目的地根）"
              hint="指向 EverSync 备份的根目录，任务数据在其 eversync/ 子目录下。"
            >
              <div className="row">
                <input
                  id="import-dest"
                  value={importDest}
                  onChange={(e) => setImportDest(e.target.value)}
                  placeholder="/Users/…/Backups/EverSync"
                  autoComplete="off"
                  spellCheck={false}
                />
                <Button onClick={() => void pickImportDir("dest")}>选择…</Button>
                <Button variant="primary" disabled={importBusy} onClick={() => void scanImport()}>
                  {importBusy ? "扫描中…" : "扫描"}
                </Button>
              </div>
            </Field>

            {importMsg && <Banner tone={messageTone(importMsg)}>{importMsg}</Banner>}

            {importScan && importScan.skipped.length > 0 && (
              <div className="field">
                <span className="field-label">已跳过 {importScan.skipped.length} 个目录</span>
                <ul className="issue-list">
                  {importScan.skipped.map(([name, reason]) => (
                    <li key={`${name}-${reason}`}>
                      <span className="mono">{name}</span>：{reason}
                    </li>
                  ))}
                </ul>
              </div>
            )}

            {importScan && importScan.candidates.length > 0 && (
              <fieldset className="pick-list">
                <legend>发现 {importScan.candidates.length} 个任务，选择一个导入</legend>
                {importScan.candidates.map((c) => (
                  <label className="pick" key={c.taskId}>
                    <input
                      type="radio"
                      name="import-pick"
                      checked={importPick?.taskId === c.taskId}
                      onChange={() => selectImportCandidate(c)}
                    />
                    <span className="mono">{c.taskId.slice(0, 8)}</span>
                    <span>{fmtDateTime(c.createdAt)}</span>
                    <span className="chip">{c.encrypted ? "加密" : "未加密"}</span>
                    <span>{c.snapshotCount} 个版本</span>
                    {!c.hasHead && <span className="chip warn">从未完成同步</span>}
                  </label>
                ))}
              </fieldset>
            )}
          </section>

          {importPick && (
            <section className="form-section" aria-labelledby="sec-import-task">
              <h2 id="sec-import-task">恢复后的任务信息</h2>
              <Field
                id="import-name"
                label="任务名称"
                hint="备份里不存任务名称（避免泄露元信息），这里重新起名。"
              >
                <input
                  id="import-name"
                  value={importName}
                  onChange={(e) => setImportName(e.target.value)}
                  autoComplete="off"
                />
              </Field>
              <Field
                id="import-source"
                label="源目录（本机路径）"
                hint="换机后路径通常不同，指定本机的备份来源目录。"
              >
                <div className="row">
                  <input
                    id="import-source"
                    value={importSource}
                    onChange={(e) => setImportSource(e.target.value)}
                    placeholder="/Users/…/Documents"
                    autoComplete="off"
                    spellCheck={false}
                  />
                  <Button onClick={() => void pickImportDir("source")}>选择…</Button>
                </div>
              </Field>
              <Field id="import-excludes" label="排除规则" hint="每行一条 glob，例如 node_modules/。">
                <textarea
                  id="import-excludes"
                  rows={3}
                  value={importExcludes}
                  onChange={(e) => setImportExcludes(e.target.value)}
                  spellCheck={false}
                />
              </Field>
              <SwitchRow checked={importAutoSync} onChange={setImportAutoSync}>
                导入后开启后台自动同步
              </SwitchRow>
              {importPick.encrypted && (
                <>
                  <div className="field">
                    <label className="field-label" htmlFor="import-password">解锁凭据</label>
                    <div className="grid-2">
                      <input
                        id="import-password"
                        type="password"
                        autoComplete="off"
                        value={importPassword}
                        onChange={(e) => setImportPassword(e.target.value)}
                        placeholder="任务口令（与密钥文件二选一）…"
                      />
                      <div className="row">
                        <input
                          value={importKeyfile}
                          onChange={(e) => setImportKeyfile(e.target.value)}
                          placeholder="密钥文件路径…"
                          aria-label="密钥文件路径"
                          autoComplete="off"
                          spellCheck={false}
                        />
                        <Button onClick={() => void pickImportKeyfile()}>选择…</Button>
                      </div>
                    </div>
                    <p className="hint">口令与密钥文件是恢复数据的唯一凭据；导入时会先校验。</p>
                  </div>
                  <SwitchRow checked={importRemember} onChange={setImportRemember}>
                    记住口令，存入系统钥匙串（密钥文件不支持记住）
                  </SwitchRow>
                </>
              )}
              <div className="form-actions">
                <Button variant="primary" disabled={importBusy || !canImport} onClick={() => void submitImport()}>
                  {importBusy ? "导入中…" : "导入任务"}
                </Button>
                <Button onClick={() => { setView("list"); void refreshTasks(); }}>取消</Button>
              </div>
            </section>
          )}
        </main>
      </div>
    );
  }

  return (
    <div className="app">
      <a className="skip" href="#main">跳到任务列表</a>
      <header className="masthead">
        <div className="brand">
          <h1>EverSync</h1>
          <p className="subtitle">备份台账：本地目录与 S3 兼容存储，加密可选。</p>
        </div>
        <div className="masthead-actions">
          <SwitchRow checked={autoStart} onChange={() => void toggleAutoStart()}>
            开机自启
          </SwitchRow>
          <Button variant="ghost" onClick={() => void exportDiagnostics()}>导出诊断</Button>
          <Button variant="ghost" onClick={() => void refreshTasks()}>刷新</Button>
          <Button
            onClick={() => {
              setMessage("");
              setImportMsg("");
              setImportScan(null);
              setImportPick(null);
              setView("import");
            }}
          >
            导入备份
          </Button>
          <Button
            variant="primary"
            onClick={() => {
              setMessage("");
              void refreshTasks();
              setView("create");
            }}
          >
            新建任务
          </Button>
        </div>
      </header>

      {message && <Banner tone={messageTone(message)}>{message}</Banner>}

      {lockedIds.length > 0 && (
        <section className="strip" aria-label="待解锁的加密任务">
          <p>以下加密任务已开启自动同步，输入一次口令即可解锁；本进程内只解锁一次，之后全自动运行。</p>
          <ul className="strip-list">
            {tasks
              .filter((t) => lockedIds.includes(t.taskId))
              .map((t) => (
                <li key={t.taskId}>
                  <span className="strip-name">{t.name}</span>
                  <Button
                    size="sm"
                    onClick={() => {
                      setPasswordPrompt(t.taskId);
                      setPromptPassword("");
                    }}
                  >
                    输入口令解锁
                  </Button>
                </li>
              ))}
          </ul>
        </section>
      )}

      <main id="main" tabIndex={-1}>
        {tasks.length === 0 ? (
          <section className="empty">
            <h2>还没有同步任务</h2>
            <p>用右上角的「新建任务」创建第一条备份；已存在的备份可以用「导入备份」找回。</p>
          </section>
        ) : (
          <div className="ledger">
            {tasks.map((t) => {
              const rt = runtime?.[t.taskId];
              const state = taskState(t, rt, lockedIds);
              return (
                <article className="entry" key={t.taskId} aria-labelledby={`task-name-${t.taskId}`}>
                  <div className="entry-head">
                    <span className="task-ref" title={`任务 ${t.taskId}`}>{t.taskId.slice(0, 8)}</span>
                    <h2 className="task-name" id={`task-name-${t.taskId}`}>{t.name}</h2>
                    <div className="stamps">
                      {stateStamp(state)}
                      {t.encryption && <Stamp>加密</Stamp>}
                      {t.passwordInKeychain && <Stamp>Keychain</Stamp>}
                    </div>
                  </div>

                  <p className="route" title={`${t.sourcePath} → ${destinationLabel(t.destination)}`}>
                    <span className="path">{t.sourcePath}</span>
                    <span className="arrow" aria-hidden="true">→</span>
                    <span className="path">{destinationLabel(t.destination)}</span>
                  </p>

                  {(rt?.lastLine ||
                    rt?.lastStats ||
                    rt?.lastResult ||
                    rt?.lastHint ||
                    (rt?.recent?.length ?? 0) > 0 ||
                    (rt?.failed?.length ?? 0) > 0) && (
                    <div className="run">
                      {typeof rt?.totalFiles === "number" && rt.totalFiles > 0 &&
                        (() => {
                          const doneFiles = rt.doneFiles ?? 0;
                          const pct = Math.max(0, Math.min(100, Math.round((doneFiles / rt.totalFiles!) * 100)));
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
                            <div className="bar-row">
                              <div
                                className="bar"
                                role="progressbar"
                                aria-label="同步进度"
                                aria-valuemin={0}
                                aria-valuemax={100}
                                aria-valuenow={pct}
                                aria-valuetext={`${doneFiles}/${rt.totalFiles} 个文件，${fmtBytes(doneBytes)}${
                                  rt.totalBytes ? ` / ${fmtBytes(rt.totalBytes)}` : ""
                                }`}
                              >
                                <div className="bar-fill" style={{ width: `${pct}%` }} />
                              </div>
                              <span className="bar-meta mono">{pct}%</span>
                              <span className="bar-meta mono">
                                {doneFiles}/{rt.totalFiles} 个文件
                              </span>
                              {rt.totalBytes ? (
                                <span className="bar-meta mono">
                                  {fmtBytes(doneBytes)} / {fmtBytes(rt.totalBytes)}
                                </span>
                              ) : null}
                              {rate > 0 && <span className="bar-meta mono">{fmtBytes(rate)}/s</span>}
                              {rate > 0 && remain > 0 && (
                                <span className="bar-meta mono">剩余约 {fmtDuration(remain)}</span>
                              )}
                            </div>
                          );
                        })()}
                      {rt?.lastLine && <p className="line mono">{rt.lastLine}</p>}
                      {rt?.lastStats && <StatLine items={rt.lastStats} />}
                      {rt?.lastHint && <p className="hint">{rt.lastHint}</p>}
                      {rt?.lastResult && <p className="result">{rt.lastResult}</p>}
                      {(rt?.failed?.length ?? 0) > 0 && (
                        <details className="fold">
                          <summary>失败 {rt!.failed!.length} 个文件，展开看原因</summary>
                          <ul className="issue-list">
                            {rt!.failed!.slice(0, 20).map(([rel, reason], i) => (
                              <li key={`${rel}-${i}`}>
                                <span className="mono">{rel}</span>：{reason}
                              </li>
                            ))}
                          </ul>
                          {rt!.failed!.length > 20 && (
                            <p className="hint">仅显示前 20 条，共 {rt!.failed!.length} 条。</p>
                          )}
                        </details>
                      )}
                      {(rt?.recent?.length ?? 0) > 0 && (
                        <details className="fold">
                          <summary>最近同步的 {rt!.recent!.length} 个文件</summary>
                          <ul className="file-list">
                            {rt!.recent!.map((f, i) => (
                              <li className="mono" key={`${f}-${i}`}>{f}</li>
                            ))}
                          </ul>
                        </details>
                      )}
                    </div>
                  )}

                  <div className="entry-actions">
                    {state === "locked" && (
                      <Button
                        variant="primary"
                        size="sm"
                        onClick={() => {
                          setPasswordPrompt(t.taskId);
                          setPromptPassword("");
                        }}
                      >
                        解锁并同步
                      </Button>
                    )}
                    {state === "syncing" && (
                      <Button variant="primary" size="sm" disabled>同步中…</Button>
                    )}
                    {state === "not_started" && (
                      <Button variant="primary" size="sm" onClick={() => void onStartSync(t)}>启动同步</Button>
                    )}
                    {state === "paused" && (
                      <Button variant="primary" size="sm" onClick={() => void togglePaused(t)}>恢复运行</Button>
                    )}
                    {(state === "done" || state === "error") && (
                      <Button variant="primary" size="sm" onClick={() => onSyncClick(t)}>立即同步</Button>
                    )}
                    <Button size="sm" disabled={rt?.running} onClick={() => void openRestore(t)}>恢复</Button>
                    {rt?.running && (
                      <Button size="sm" variant="danger" onClick={() => void cancelTask(t)}>取消</Button>
                    )}
                    <Button
                      size="sm"
                      aria-expanded={menuTaskId === t.taskId}
                      aria-controls={`more-menu-${t.taskId}`}
                      onClick={() => setMenuTaskId(menuTaskId === t.taskId ? null : t.taskId)}
                    >
                      更多
                    </Button>
                    <SwitchRow className="auto-sync" checked={t.autoSync} onChange={() => void toggleAutoSync(t)}>
                      自动同步
                    </SwitchRow>
                  </div>

                  {menuTaskId === t.taskId && (
                    <div
                      className="more-menu"
                      id={`more-menu-${t.taskId}`}
                      role="group"
                      aria-label="更多操作"
                      onClick={() => setMenuTaskId(null)}
                    >
                        <Button size="sm" disabled={rt?.running} onClick={() => void runGc(t)}>
                          清理旧快照
                        </Button>
                        <Button size="sm" onClick={() => void toggleHistory(t)}>
                          {historyTaskId === t.taskId ? "收起同步历史" : "同步历史"}
                        </Button>
                        <Button size="sm" onClick={() => openRetention(t)}>
                          {retentionTaskId === t.taskId ? "收起保留策略" : "保留策略"}
                        </Button>
                        <Button size="sm" onClick={() => openEdit(t)}>
                          {editTaskId === t.taskId ? "收起编辑" : "编辑任务"}
                        </Button>
                        {t.encryption && (
                          <Button size="sm" onClick={() => void openKeysPanel(t)}>密钥管理</Button>
                        )}
                        {!["paused", "not_started", "locked"].includes(state) && (
                          <Button size="sm" disabled={rt?.running} onClick={() => void togglePaused(t)}>
                            暂停
                          </Button>
                        )}
                        <Button size="sm" variant="danger" onClick={() => void deleteTask(t)}>删除任务</Button>
                    </div>
                  )}

                  {historyTaskId === t.taskId && (
                    <section className="panel" aria-label="同步历史">
                      <h3>同步历史</h3>
                      {historyMsg && <p className="note">{historyMsg}</p>}
                      {!historyMsg && historyRows.length === 0 && (
                        <p className="note">还没有记录；完成一轮同步后这里会出现行条目。</p>
                      )}
                      {historyRows.length > 0 && (
                        <div className="table-wrap">
                          <table className="ledger-table">
                            <thead>
                              <tr>
                                <th>时间</th>
                                <th className="num">扫描</th>
                                <th className="num">变更</th>
                                <th className="num">未变</th>
                                <th className="num">上传块</th>
                                <th className="num">上传量</th>
                                <th className="num">失败</th>
                              </tr>
                            </thead>
                            <tbody>
                              {historyRows.map((h, i) => (
                                <tr key={`${h.at}-${i}`}>
                                  <td className="mono">{fmtDateTime(h.at)}</td>
                                  <td className="num">{h.scannedFiles}</td>
                                  <td className="num">{h.changedFiles}</td>
                                  <td className="num">{h.unchangedFiles}</td>
                                  <td className="num">{h.uploadedBlocks}</td>
                                  <td className="num">{fmtBytes(h.uploadedBytes)}</td>
                                  <td className={h.failedCount > 0 ? "num err" : "num"}>{h.failedCount}</td>
                                </tr>
                              ))}
                            </tbody>
                          </table>
                        </div>
                      )}
                    </section>
                  )}

                  {retentionTaskId === t.taskId && (
                    <section className="panel" aria-label="保留策略">
                      <h3>保留策略</h3>
                      <Segment
                        label="保留策略"
                        value={retentionKind}
                        onChange={(v) => setRetentionKind(v)}
                        options={[
                          { value: "count", label: "按数量" },
                          { value: "days", label: "按天数" },
                          { value: "unlimited", label: "不清理" },
                        ]}
                      />
                      {retentionKind !== "unlimited" && (
                        <div className="row">
                          <label className="field-label" htmlFor={`retention-value-${t.taskId}`}>
                            {retentionKind === "count" ? "保留快照数" : "保留天数"}
                          </label>
                          <input
                            id={`retention-value-${t.taskId}`}
                            value={retentionValue}
                            onChange={(e) => setRetentionValue(e.target.value)}
                            placeholder={retentionKind === "count" ? "30" : "7"}
                            inputMode="numeric"
                            autoComplete="off"
                          />
                        </div>
                      )}
                      <p className="note">
                        当前：{retentionLabel(t.retention)}。当前版本指向的快照永不淘汰；清理分两阶段，标记 24 小时后才删除。
                      </p>
                      <div className="panel-actions">
                        <Button size="sm" variant="primary" onClick={() => void saveRetention(t)}>保存策略</Button>
                        {retentionMsg && <span className="note">{retentionMsg}</span>}
                      </div>
                    </section>
                  )}

                  {editTaskId === t.taskId && (
                    <section className="panel" aria-label="编辑任务">
                      <h3>编辑任务</h3>
                      <Field id={`edit-name-${t.taskId}`} label="任务名称">
                        <input
                          id={`edit-name-${t.taskId}`}
                          value={editName}
                          onChange={(e) => setEditName(e.target.value)}
                          autoComplete="off"
                        />
                      </Field>
                      <Field id={`edit-source-${t.taskId}`} label="源目录">
                        <div className="row">
                          <input
                            id={`edit-source-${t.taskId}`}
                            value={editSource}
                            onChange={(e) => setEditSource(e.target.value)}
                            autoComplete="off"
                            spellCheck={false}
                          />
                          <Button size="sm" onClick={() => void pickEditSource()}>选择…</Button>
                        </div>
                      </Field>
                      <Field id={`edit-excludes-${t.taskId}`} label="排除规则" hint="每行一条 glob，例如 node_modules/。">
                        <textarea
                          id={`edit-excludes-${t.taskId}`}
                          rows={3}
                          value={editExcludes}
                          onChange={(e) => setEditExcludes(e.target.value)}
                          spellCheck={false}
                        />
                      </Field>
                      <p className="note">目的地与加密开关不可更改：换目的地等于全量重传，切加密等于新建任务。</p>
                      <div className="panel-actions">
                        <Button size="sm" variant="primary" disabled={editBusy} onClick={() => void saveEdit(t)}>
                          {editBusy ? "保存中…" : "保存"}
                        </Button>
                        <Button size="sm" onClick={() => setEditTaskId(null)}>关闭</Button>
                      </div>
                      {editMsg && <p className="note">{editMsg}</p>}
                    </section>
                  )}

                  {forceDeleteId === t.taskId && (
                    <Banner tone="alert">
                      该任务仍在同步，暂时不能删除；本轮结束后再删，或强制删除（正在进行的写入会持续到本轮结束）。
                      <Button size="sm" variant="danger" onClick={() => void deleteTask(t, true)}>
                        强制删除
                      </Button>
                    </Banner>
                  )}

                  {restoreTaskId === t.taskId && (
                    <section className="panel" aria-label="恢复">
                      <h3>恢复到本地目录</h3>
                      {t.encryption && (
                        <>
                          <div className="row">
                            <input
                              id={`restore-pw-${t.taskId}`}
                              type="password"
                              autoComplete="off"
                              value={restorePassword}
                              onChange={(e) => setRestorePassword(e.target.value)}
                              placeholder={t.passwordInKeychain ? "口令已存钥匙串，可留空…" : "输入任务口令…"}
                              aria-label="恢复口令"
                            />
                            <Button size="sm" onClick={() => void loadSnapshotsWithPassword(t)}>解锁并刷新</Button>
                          </div>
                          <div className="row">
                            <input
                              value={restoreKeyfile}
                              onChange={(e) => setRestoreKeyfile(e.target.value)}
                              placeholder="或密钥文件路径…"
                              aria-label="密钥文件路径"
                              autoComplete="off"
                              spellCheck={false}
                            />
                          </div>
                        </>
                      )}
                      {snapshots.length > 0 ? (
                        <Field id={`restore-snap-${t.taskId}`} label="快照（最新在前）">
                          <select
                            id={`restore-snap-${t.taskId}`}
                            value={selectedSnap}
                            onChange={(e) => {
                              setSelectedSnap(e.target.value);
                              setDeletedFiles([]);
                              setDeletedMsg("");
                            }}
                          >
                            {snapshots.map((s) => (
                              <option key={s.objName} value={s.objName}>
                                {fmtDateTime(s.createdAt)}，{s.fileCount} 个文件
                              </option>
                            ))}
                          </select>
                        </Field>
                      ) : (
                        <p className="note">
                          还没有可列出的快照{t.encryption ? "；输入口令解锁后刷新。" : "。"}
                        </p>
                      )}
                      <Field
                        id={`restore-target-${t.taskId}`}
                        label="目标目录"
                        hint="目标须为空目录；勾选允许覆盖后才能写入非空目录。"
                      >
                        <div className="row">
                          <input
                            id={`restore-target-${t.taskId}`}
                            value={restoreTarget}
                            onChange={(e) => setRestoreTarget(e.target.value)}
                            placeholder="/Users/…/Restored"
                            autoComplete="off"
                            spellCheck={false}
                          />
                          <Button size="sm" onClick={() => void pickRestoreTarget()}>选择…</Button>
                        </div>
                      </Field>
                      <Field
                        id={`restore-prefix-${t.taskId}`}
                        label="只恢复子目录或单文件（可选）"
                        hint="留空恢复整个快照；以 / 结尾表示子目录。"
                      >
                        <input
                          id={`restore-prefix-${t.taskId}`}
                          value={restorePathPrefix}
                          onChange={(e) => setRestorePathPrefix(e.target.value)}
                          placeholder="例如 docs/ 或 docs/readme.md"
                          autoComplete="off"
                          spellCheck={false}
                        />
                      </Field>
                      <div className="panel-actions">
                        <Button size="sm" onClick={() => void loadDeleted(t)}>查看该快照中被删除的文件</Button>
                      </div>
                      {deletedMsg && <p className="note">{deletedMsg}</p>}
                      {deletedFiles.length > 0 && (
                        <div className="table-wrap">
                          <table className="ledger-table">
                            <thead>
                              <tr>
                                <th>已删除文件</th>
                                <th className="num">大小</th>
                                <th />
                              </tr>
                            </thead>
                            <tbody>
                              {deletedFiles.map((f) => (
                                <tr key={f.path}>
                                  <td className="mono">{f.path}</td>
                                  <td className="num">{fmtBytes(f.size)}</td>
                                  <td className="num">
                                    <Button size="sm" disabled={rt?.running} onClick={() => void runRestore(t, f.path)}>
                                      恢复此文件
                                    </Button>
                                  </td>
                                </tr>
                              ))}
                            </tbody>
                          </table>
                        </div>
                      )}
                      <SwitchRow checked={allowOverwrite} onChange={setAllowOverwrite}>
                        允许写入非空目录（同名文件会被覆盖）
                      </SwitchRow>
                      <div className="panel-actions">
                        <Button size="sm" variant="primary" disabled={rt?.running} onClick={() => void runRestore(t)}>
                          开始恢复
                        </Button>
                        <Button size="sm" onClick={() => setRestoreTaskId(null)}>关闭</Button>
                      </div>
                      {restoreMsg && <p className="note">{restoreMsg}</p>}
                    </section>
                  )}

                  {keysPanel === t.taskId && (
                    <section className="panel" aria-label="密钥管理">
                      <h3>密钥管理</h3>
                      {keysInfo && (
                        <p className="note">
                          凭据状态：{keysInfo.hasPassword ? "已配置口令" : "无口令"}
                          {keysInfo.hasKeyfile ? "，已配置密钥文件" : ""}
                          {keysInfo.passwordInKeychain ? "，口令已存钥匙串" : ""}。
                        </p>
                      )}
                      <p className="warn-note">
                        口令与密钥文件是恢复数据的唯一凭据。两者全部丢失或文件损坏后，数据将
                        <strong>永久无法恢复</strong>——EverSync 不托管任何副本。
                      </p>
                      <section className="sub-section" aria-labelledby={`keys-pw-${t.taskId}`}>
                        <h4 id={`keys-pw-${t.taskId}`}>变更口令</h4>
                        <div className="row">
                          <input
                            type="password"
                            autoComplete="off"
                            value={oldPw}
                            onChange={(e) => setOldPw(e.target.value)}
                            placeholder="当前口令…"
                            aria-label="当前口令"
                          />
                          <input
                            type="password"
                            autoComplete="new-password"
                            value={newPw}
                            onChange={(e) => setNewPw(e.target.value)}
                            placeholder="新口令（至少 8 个字符）…"
                            aria-label="新口令"
                          />
                          <input
                            type="password"
                            autoComplete="new-password"
                            value={newPw2}
                            onChange={(e) => setNewPw2(e.target.value)}
                            placeholder="再输一次新口令…"
                            aria-label="确认新口令"
                          />
                          <Button size="sm" onClick={() => void submitChangePassword(t)}>变更口令</Button>
                        </div>
                      </section>
                      <section className="sub-section" aria-labelledby={`keys-kf-${t.taskId}`}>
                        <h4 id={`keys-kf-${t.taskId}`}>密钥文件</h4>
                        <p className="note">
                          生成新的密钥文件并保存到安全位置（密码管理器附件、加密 U 盘）。重新生成会使旧文件作废。
                        </p>
                        <div className="row">
                          <input
                            type="password"
                            autoComplete="off"
                            value={kfPw}
                            onChange={(e) => setKfPw(e.target.value)}
                            placeholder="当前口令（已存钥匙串可留空）…"
                            aria-label="当前口令"
                          />
                          <Button size="sm" onClick={() => void generateKeyfile(t)}>生成密钥文件…</Button>
                        </div>
                      </section>
                      {keysMsg && <p className="note">{keysMsg}</p>}
                      <div className="panel-actions">
                        <Button size="sm" onClick={() => setKeysPanel(null)}>关闭</Button>
                      </div>
                    </section>
                  )}

                  {passwordPrompt === t.taskId && (
                    <section className="panel" aria-label="解锁并同步">
                      <h3>解锁并同步</h3>
                      <div className="row">
                        <input
                          type="password"
                          autoComplete="off"
                          value={promptPassword}
                          onChange={(e) => setPromptPassword(e.target.value)}
                          placeholder="任务口令（已存钥匙串可留空）…"
                          aria-label="任务口令"
                        />
                        <input
                          value={promptKeyfile}
                          onChange={(e) => setPromptKeyfile(e.target.value)}
                          placeholder="或密钥文件路径…"
                          aria-label="密钥文件路径"
                          autoComplete="off"
                          spellCheck={false}
                        />
                        <Button size="sm" onClick={() => void pickKeyfileForPrompt()}>选择…</Button>
                      </div>
                      <div className="panel-actions">
                        <Button
                          size="sm"
                          variant="primary"
                          onClick={() => {
                            startSync(t, promptPassword, promptKeyfile);
                            setPasswordPrompt(null);
                            setPromptKeyfile("");
                          }}
                        >
                          解锁并同步
                        </Button>
                        <Button size="sm" onClick={() => setPasswordPrompt(null)}>取消</Button>
                      </div>
                    </section>
                  )}

                  {t.destination.kind === "local" && (
                    <p className="footnote">
                      本地目的地的上传由云客户端自行完成；跨机恢复前，先确认客户端已同步完成。
                    </p>
                  )}
                </article>
              );
            })}
          </div>
        )}
      </main>
    </div>
  );
}
