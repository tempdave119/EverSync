/** 纯展示组件：只拼结构与类名，不持有状态、不调用后端。 */
import type { ButtonHTMLAttributes, ReactNode } from "react";

type ButtonProps = ButtonHTMLAttributes<HTMLButtonElement> & {
  variant?: "primary" | "danger" | "ghost";
  size?: "sm";
};

/** 统一按钮：默认描边，primary 实底，ghost 无边框，danger 红色语义。 */
export function Button(props: ButtonProps) {
  const { variant, size, className, type = "button", ...rest } = props;
  const cls = ["btn", variant, size, className].filter(Boolean).join(" ");
  return <button type={type} className={cls} {...rest} />;
}

/** 表单字段：可见 label（htmlFor 绑定）+ 控件 + 可选提示。 */
export function Field(props: { id: string; label: string; hint?: ReactNode; children: ReactNode }) {
  return (
    <div className="field">
      <label className="field-label" htmlFor={props.id}>
        {props.label}
      </label>
      {props.children}
      {props.hint != null && <p className="hint">{props.hint}</p>}
    </div>
  );
}

/** 复选框行：label 包裹控件，整行可点，没有死区。 */
export function SwitchRow(props: {
  checked: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  className?: string;
  children: ReactNode;
}) {
  return (
    <label className={["switch", props.className].filter(Boolean).join(" ")}>
      <input
        type="checkbox"
        checked={props.checked}
        disabled={props.disabled}
        onChange={(e) => props.onChange(e.target.checked)}
      />
      <span>{props.children}</span>
    </label>
  );
}

/** 两三个互斥选项的分段控件（radiogroup 语义）。 */
export function Segment<T extends string>(props: {
  label: string;
  value: T;
  onChange: (v: T) => void;
  options: { value: T; label: string }[];
}) {
  return (
    <div className="segment" role="radiogroup" aria-label={props.label}>
      {props.options.map((o) => (
        <label key={o.value} className={props.value === o.value ? "on" : undefined}>
          <input
            type="radio"
            name={props.label}
            checked={props.value === o.value}
            onChange={() => props.onChange(o.value)}
          />
          {o.label}
        </label>
      ))}
    </div>
  );
}

/** 消息条：失败用 role=alert 立即播报；普通提示用 role=status 排队播报。 */
export function Banner(props: { tone?: "info" | "alert"; children: ReactNode }) {
  const alert = props.tone === "alert";
  return (
    <div
      className={alert ? "banner alert" : "banner"}
      role={alert ? "alert" : "status"}
      aria-live={alert ? "assertive" : "polite"}
    >
      {props.children}
    </div>
  );
}

export type StampTone = "sync" | "done" | "lock" | "pause" | "err" | "quiet";

/** 状态印章：方角小戳，颜色只表达状态本身。 */
export function Stamp(props: { tone?: StampTone; children: ReactNode }) {
  return <span className={props.tone ? `stamp ${props.tone}` : "stamp"}>{props.children}</span>;
}

export interface Stat {
  label: string;
  value: string;
  tone?: "err";
}

/** 账目数字行：等宽数字 + 细线分栏。 */
export function StatLine(props: { items: Stat[] }) {
  return (
    <dl className="stats">
      {props.items.map((s, i) => (
        <div className={s.tone === "err" ? "stat err" : "stat"} key={`${s.label}-${i}`}>
          <dt>{s.label}</dt>
          <dd>{s.value}</dd>
        </div>
      ))}
    </dl>
  );
}
