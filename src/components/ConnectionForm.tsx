import { useRef, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  api,
  describeError,
  KIND_LABEL,
  newProfile,
  serverLabel,
  withoutSecrets,
  type ConnectionKind,
  type ConnectionProfile,
  type IapConfig,
  type McpAccess,
  type RecordMode,
  type SslConfig,
  type SshAuth,
  type SslMode,
} from "../api";

interface Props {
  initial: ConnectionProfile;
  onSaved: (p: ConnectionProfile) => void;
  onCancel: () => void;
  onDelete?: () => void;
}

type Tab = "general" | "ssl" | "ssh" | "iap";

const SSL_MODES: { value: SslMode; label: string }[] = [
  { value: "disabled", label: "不加密" },
  { value: "required", label: "加密，不驗證憑證" },
  { value: "verify_ca", label: "加密，驗證 CA" },
  { value: "verify_identity", label: "加密，驗證 CA 與主機名稱" },
];

type Cloud = NonNullable<SslConfig["cloud"]>;

const CLOUDS: { value: Cloud; label: string; mode: SslMode; hint: string }[] = [
  {
    value: "aws",
    label: "AWS RDS / Aurora",
    mode: "verify_identity",
    hint: "已套用 app 內建的 AWS RDS CA（所有區域）。「主機」請填 RDS 的 endpoint（xxx.rds.amazonaws.com），不要填 IP，否則主機名稱驗證會失敗。",
  },
  {
    value: "gcp",
    label: "Google Cloud SQL",
    mode: "verify_ca",
    hint: "到 Cloud SQL 主控台 → 連線 → 安全性，下載伺服器 CA（server-ca.pem），在下面選這個檔案。用 IP 連線所以不驗證主機名稱。如果執行個體要求用戶端憑證，再選 client-cert.pem 和 client-key.pem。",
  },
  {
    value: "azure",
    label: "Azure Database for MySQL",
    mode: "verify_identity",
    hint: "Azure 的憑證由 DigiCert 簽發，app 內建的根憑證就能驗證，CA 欄位留空即可。「主機」填 xxx.mysql.database.azure.com。",
  },
];

/** TLS presets for managed PostgreSQL. */
const PG_CLOUDS: { value: Cloud; label: string; mode: SslMode; hint: string }[] = [
  {
    value: "aws",
    label: "AWS RDS / Aurora PostgreSQL",
    mode: "verify_identity",
    hint: "已套用 app 內建的 AWS RDS CA（所有區域）。「主機」請填 RDS 的 endpoint（xxx.rds.amazonaws.com），不要填 IP。RDS PostgreSQL 15 起預設要求 SSL（rds.force_ssl）。",
  },
  {
    value: "gcp",
    label: "Google Cloud SQL for PostgreSQL",
    mode: "verify_ca",
    hint: "到 Cloud SQL 主控台 → 連線 → 安全性，下載伺服器 CA（server-ca.pem），在下面選這個檔案。用 IP 連線所以不驗證主機名稱。",
  },
  {
    value: "azure",
    label: "Azure Database for PostgreSQL",
    mode: "verify_identity",
    hint: "憑證由 DigiCert 簽發，app 內建的根憑證就能驗證，CA 欄位留空即可。「主機」填 xxx.postgres.database.azure.com。",
  },
];

/** TLS presets for managed Redis. */
const REDIS_CLOUDS: { value: Cloud; label: string; mode: SslMode; hint: string }[] = [
  {
    value: "aws",
    label: "AWS ElastiCache / MemoryDB",
    mode: "verify_identity",
    hint: "需要開啟「傳輸中加密」。憑證由 Amazon 簽發，系統內建的根憑證就能驗證，CA 欄位留空即可。「主機」請填 endpoint（xxx.cache.amazonaws.com），不要填 IP。ElastiCache 只能從 VPC 內連線，通常要搭配「SSH 通道」經由同一個 VPC 的 EC2 跳板機。",
  },
  {
    value: "gcp",
    label: "GCP Memorystore for Redis",
    mode: "verify_ca",
    hint: "到 Memorystore 執行個體頁面下載伺服器 CA（server-ca.pem），在下面選這個檔案。用 IP 連線所以不驗證主機名稱。有開啟 AUTH 的話，把 AUTH 字串填在「一般」頁的密碼欄。",
  },
];

/** The cloud a host name points at, to suggest its settings. */
function cloudOf(host: string, kind: ConnectionKind): Cloud | null {
  const h = host.trim().toLowerCase();
  if (kind === "redis") return h.endsWith(".cache.amazonaws.com") || h.includes(".memorydb.") ? "aws" : null;
  if (h.endsWith(".rds.amazonaws.com") || h.endsWith(".rds.amazonaws.com.cn")) return "aws";
  if (h.endsWith(".database.azure.com")) return "azure";
  return null;
}

/** The parts of a profile that decide which server and login a list is for. */
const loginKey = (p: ConnectionProfile) => JSON.stringify([p.host, p.port, p.user, p.password, p.ssl, p.ssh, p.iap]);

/** The passwords a saved profile already has. */
type Saved = { password: string; ssh_password: string; passphrase: string };

function savedSecrets(p: ConnectionProfile): Saved {
  const auth = p.ssh?.auth;
  return {
    password: p.password ?? "",
    ssh_password: auth?.method === "password" ? auth.password : "",
    passphrase: auth?.method === "key" ? (auth.passphrase ?? "") : "",
  };
}

/** `p` with every empty password field replaced by the saved one. */
function withSaved(p: ConnectionProfile, saved: Saved): ConnectionProfile {
  const auth = p.ssh?.auth;
  const ssh =
    p.ssh && auth
      ? {
          ...p.ssh,
          auth:
            auth.method === "password"
              ? { ...auth, password: auth.password || saved.ssh_password }
              : { ...auth, passphrase: auth.passphrase || saved.passphrase || null },
        }
      : p.ssh;
  return { ...p, password: p.password || saved.password, ssh };
}

export function ConnectionForm({ initial, onSaved, onCancel, onDelete }: Props) {
  // Saved passwords are never put back in the fields, so not even their
  // length shows; an empty field keeps them.
  const [saved, setSaved] = useState<Saved>(() => savedSecrets(initial));
  // A new connection starts by picking what kind of server it is.
  const [p, setP] = useState<ConnectionProfile>(() =>
    initial.kind || initial.id ? withoutSecrets(initial) : newProfile(),
  );
  const full = withSaved(p, saved);
  const keptNote = (key: keyof Saved) =>
    saved[key] ? (
      <span className="field-note">
        已儲存，留空則沿用。
        <button type="button" className="link" onClick={() => setSaved((s) => ({ ...s, [key]: "" }))}>
          清除已儲存的值
        </button>
      </span>
    ) : null;
  const [choosing, setChoosing] = useState(!initial.id && !initial.kind);
  const redis = p.kind === "redis";
  const pg = p.kind === "postgres";
  const clouds = redis ? REDIS_CLOUDS : pg ? PG_CLOUDS : CLOUDS;
  const [tab, setTab] = useState<Tab>("general");
  const [status, setStatus] = useState<{ ok: boolean; text: string } | null>(null);
  const [busy, setBusy] = useState(false);

  const set = (patch: Partial<ConnectionProfile>) => setP((old) => ({ ...old, ...patch }));
  const setSsl = (patch: Partial<ConnectionProfile["ssl"]>) =>
    setP((old) => ({ ...old, ssl: { ...old.ssl, ...patch } }));
  const setSsh = (patch: Partial<NonNullable<ConnectionProfile["ssh"]>>) =>
    setP((old) => (old.ssh ? { ...old, ssh: { ...old.ssh, ...patch } } : old));
  const setAuth = (auth: SshAuth) => setSsh({ auth });
  // Through IAP the VM name stands in for the host it replaces: the
  // database's host alone, the SSH host with SSH.
  const setIap = (patch: Partial<IapConfig>) =>
    setP((old) => {
      if (!old.iap) return old;
      const iap = { ...old.iap, ...patch };
      const name = iap.instance.trim();
      return old.ssh ? { ...old, iap, ssh: { ...old.ssh, host: name } } : { ...old, iap, host: name };
    });
  const iapOnly = !!p.iap && !p.ssh;
  const viaSocket = !!p.ssh?.socket_path;
  const defaultSocket = redis ? "/var/run/redis/redis-server.sock" : "/run/mysqld/mysqld.sock";

  // Databases on the server, offered for the default database.
  const [databases, setDatabases] = useState<{ key: string; names: string[]; error?: string } | null>(null);
  const loading = useRef<string | null>(null);
  const loadDatabases = async (force = false) => {
    const key = loginKey(full);
    if (!p.host.trim() || !p.user.trim() || loading.current === key) return;
    if (!force && databases?.key === key) return;
    loading.current = key;
    try {
      const names = await api.listServerDatabases(full);
      setDatabases({ key, names });
    } catch (e) {
      setDatabases({ key, names: [], error: describeError(e) });
    } finally {
      loading.current = null;
    }
  };
  const dbList = databases?.key === loginKey(full) ? databases : null;
  const [dbOpen, setDbOpen] = useState(false);
  const typed = (p.database ?? "").trim().toLowerCase();
  const allNames = dbList?.names ?? [];
  // Everything while the field holds a full name, otherwise what matches.
  const dbChoices =
    !typed || allNames.some((n) => n.toLowerCase() === typed)
      ? allNames
      : allNames.filter((n) => n.toLowerCase().includes(typed));

  const applyCloud = async (cloud: Cloud | null) => {
    if (!cloud) return setSsl({ cloud: null });
    const preset = clouds.find((c) => c.value === cloud)!;
    const ca_path = redis
      ? cloud === "aws"
        ? null
        : p.ssl.ca_path?.includes("aws-rds-global-bundle")
          ? null
          : (p.ssl.ca_path ?? null)
      : cloud === "aws"
        ? await api.awsRdsCaPath().catch(() => p.ssl.ca_path ?? null)
        : cloud === "azure"
          ? null
          : p.ssl.ca_path?.includes("aws-rds-global-bundle")
            ? null
            : (p.ssl.ca_path ?? null);
    setSsl({ cloud, mode: preset.mode, ca_path });
  };
  const suggestedCloud = !p.ssl.cloud ? cloudOf(p.host, p.kind ?? "mysql") : null;

  const pickFile = async (field: "ca_path" | "cert_path" | "key_path") => {
    const picked = await openDialog({
      multiple: false,
      filters: [
        { name: "憑證 / 金鑰", extensions: ["pem", "crt", "cer", "key", "der"] },
        { name: "所有檔案", extensions: ["*"] },
      ],
    });
    if (typeof picked === "string") setSsl({ [field]: picked });
  };

  const test = async () => {
    setBusy(true);
    setStatus(null);
    try {
      const info = await api.testConnection(full);
      const extras = [info.tls && "TLS", p.iap && "IAP", p.ssh && "SSH"].filter(Boolean).join("、");
      setStatus({ ok: true, text: `連線成功：${info.server_version}${extras ? `（${extras}）` : ""}` });
      if (!redis) loadDatabases();
    } catch (e) {
      setStatus({ ok: false, text: describeError(e) });
    } finally {
      setBusy(false);
    }
  };

  const save = async (e: React.FormEvent) => {
    e.preventDefault();
    try {
      onSaved(await api.saveConnection({ ...full, name: p.name.trim() || serverLabel(p) }));
    } catch (err) {
      setStatus({ ok: false, text: describeError(err) });
    }
  };

  if (choosing) {
    return (
      <div className="conn-form">
        <h2>新增連線</h2>
        <p className="hint">先選擇要連線的資料庫類型：</p>
        <div className="kind-choices">
          <button
            type="button"
            className="kind-choice"
            autoFocus
            onClick={() => (setP(newProfile("mysql")), setChoosing(false))}
          >
            <strong>MySQL / MariaDB</strong>
            <span className="muted">SQL 編輯器、資料表瀏覽、Explain、伺服器管理</span>
          </button>
          <button type="button" className="kind-choice" onClick={() => (setP(newProfile("postgres")), setChoosing(false))}>
            <strong>PostgreSQL</strong>
            <span className="muted">SQL 編輯器、schema 與資料表瀏覽、Explain</span>
          </button>
          <button type="button" className="kind-choice" onClick={() => (setP(newProfile("redis")), setChoosing(false))}>
            <strong>Redis</strong>
            <span className="muted">Key 瀏覽（SCAN）、值的檢視、指令列</span>
          </button>
        </div>
        <div className="actions">
          <span className="spacer" />
          <button type="button" onClick={onCancel}>
            取消
          </button>
        </div>
      </div>
    );
  }

  return (
    <form className="conn-form" onSubmit={save}>
      <h2>
        {initial.id ? "編輯連線" : "新增連線"} <span className={`badge kind-${p.kind ?? "mysql"}`}>{KIND_LABEL[p.kind ?? "mysql"]}</span>
        {!initial.id && !initial.kind && (
          <button type="button" className="link small-text" onClick={() => setChoosing(true)}>
            換類型
          </button>
        )}
      </h2>
      <div className="tabs">
        {(["general", "ssl", "ssh", "iap"] as Tab[]).map((t) => (
          <button type="button" key={t} className={tab === t ? "active" : ""} onClick={() => setTab(t)}>
            {t === "general" ? "一般" : t === "ssl" ? (redis ? "TLS" : "SSL/TLS") : t === "ssh" ? "SSH 通道" : "GCP IAP"}
          </button>
        ))}
      </div>

      {tab === "general" && (
        <div className="fields">
          <label>
            名稱
            <input value={p.name} placeholder={serverLabel(p)} onChange={(e) => set({ name: e.target.value })} />
          </label>
          <div className="row">
            {viaSocket ? (
              <div className="field-group grow">
                <span>主機</span>
                <span className="field-note">
                  經由 SSH 連到跳板機上的 socket 檔 <code>{p.ssh!.socket_path}</code>，到「SSH 通道」頁修改。
                </span>
              </div>
            ) : iapOnly ? (
              <div className="field-group grow">
                <span>主機</span>
                <span className="field-note">
                  經由 GCP IAP 連到 VM「{p.iap!.instance || "（未填）"}」，到「GCP IAP」頁修改。
                </span>
              </div>
            ) : (
            <label className="grow">
              主機
              <input required value={p.host} onChange={(e) => set({ host: e.target.value })} />
            </label>
            )}
            {!viaSocket && (
            <label className="port">
              {iapOnly ? "VM 上的埠號" : "埠號"}
              <input
                type="number"
                required
                value={p.port}
                onChange={(e) => set({ port: Number(e.target.value) })}
              />
            </label>
            )}
          </div>
          {redis ? (
            <label>
              使用者名稱（選填）
              <input value={p.user} placeholder="default" onChange={(e) => set({ user: e.target.value })} />
              <span className="field-note">Redis 6 以上的 ACL 使用者；只設了 requirepass 的話留空，只填密碼。</span>
            </label>
          ) : (
          <label>
            使用者
            <input required value={p.user} onChange={(e) => set({ user: e.target.value })} />
          </label>
          )}
          <label>
            密碼
            <input type="password" value={p.password ?? ""} onChange={(e) => set({ password: e.target.value })} />
            {keptNote("password")}
            <span className="field-note">macOS 與 Windows 上存在系統鑰匙圈，不會寫進 app 的資料庫檔案。</span>
          </label>
          <label>
            執行紀錄
            <select value={p.record_mode ?? "auto"} onChange={(e) => set({ record_mode: e.target.value as RecordMode })}>
              <option value="auto">跟隨設定：依「設定」裡的預設紀錄</option>
              <option value="on">預設紀錄：新分頁打開紀錄，可以手動關閉</option>
              <option value="off">預設不紀錄：新分頁關閉紀錄，可以手動打開</option>
              <option value="forced">強制紀錄：每次執行都會紀錄，不能關閉</option>
            </select>
            <span className="field-note">
              {p.record_mode === "forced"
                ? `這個連線在編輯器執行的每個${redis ? "指令" : " SQL "}都會存進紀錄清單，分頁上的紀錄開關會鎖住。`
                : `在編輯器執行的${redis ? "指令" : " SQL "}要不要存進紀錄清單。`}
            </span>
          </label>
          {redis ? (
            <label>
              預設資料庫
              <select value={p.redis_db ?? 0} onChange={(e) => set({ redis_db: Number(e.target.value) })}>
                {Array.from({ length: 16 }, (_, i) => (
                  <option key={i} value={i}>
                    db{i}
                  </option>
                ))}
              </select>
              <span className="field-note">連線後先選這個資料庫（SELECT）。叢集模式只有 db0。</span>
            </label>
          ) : (
          <>
          <div className="field-group db-field">
            <span>{pg ? "資料庫" : "預設資料庫（選填）"}</span>
            <div className="input-with-button">
              <input
                value={p.database ?? ""}
                placeholder="點一下載入伺服器上的資料庫，或直接輸入"
                onFocus={() => {
                  setDbOpen(true);
                  loadDatabases();
                }}
                onBlur={() => setTimeout(() => setDbOpen(false), 150)}
                onChange={(e) => (set({ database: e.target.value }), setDbOpen(true))}
              />
              <button type="button" className="small" onClick={() => loadDatabases(true)} title="重新讀取資料庫清單">
                ↻
              </button>
            </div>
            {dbOpen && dbChoices.length > 0 && (
              <ul className="db-suggest">
                {dbChoices.map((n) => (
                  <li key={n}>
                    <button
                      type="button"
                      className={n === p.database ? "active" : undefined}
                      onMouseDown={(e) => e.preventDefault()}
                      onClick={() => (set({ database: n }), setDbOpen(false))}
                    >
                      {n}
                    </button>
                  </li>
                ))}
              </ul>
            )}
            {dbList?.error && <span className="field-note bad">讀不到資料庫清單：{dbList.error}</span>}
            {dbList && !dbList.error && (
              <span className="field-note">伺服器上有 {dbList.names.length} 個資料庫，點輸入框就能選。</span>
            )}
            {pg && (
              <span className="field-note">
                PostgreSQL 一條連線只連一個資料庫（空白時用 postgres）；連線後左側列出它的 schema。
              </span>
            )}
          </div>
          </>
          )}
          <label>
            AI 工具（MCP）
            <select value={p.mcp ?? "read_only"} onChange={(e) => set({ mcp: e.target.value as McpAccess })}>
              <option value="read_only">
                {redis ? "唯讀：只能讀取（GET、HGETALL、SCAN、TTL、INFO 等）" : "唯讀：只能查詢（SELECT、SHOW、EXPLAIN）"}
              </option>
              <option value="read_write">
                {redis ? "可寫入：可以新增、修改、刪除 key" : "可寫入：可以新增、修改、刪除資料和改結構"}
              </option>
              <option value="off">關閉：AI 工具看不到這個連線</option>
            </select>
            <span className="field-note">
              {p.mcp === "read_write"
                ? `⚠️ 接上 MCP 的 AI 工具（例如 Claude）可以直接修改這個${redis ? " Redis" : "資料庫"}。每次執行都會留在紀錄清單。`
                : `接上 MCP 的 AI 工具（例如 Claude）能用這個連線做什麼。${redis ? "讀到的值" : "查詢結果"}會傳給該 AI 工具；每次執行都會留在紀錄清單。`}
              {redis && " FLUSHALL、FLUSHDB、KEYS、腳本、CONFIG SET 等需要確認的指令一律不讓 AI 工具執行。"}
            </span>
          </label>
        </div>
      )}

      {tab === "ssl" && (
        <div className="fields">
          <label>
            雲端服務
            <select value={p.ssl.cloud ?? ""} onChange={(e) => applyCloud((e.target.value || null) as Cloud | null)}>
              <option value="">自己架設 / 其他</option>
              {clouds.map((c) => (
                <option key={c.value} value={c.value}>
                  {c.label}
                </option>
              ))}
            </select>
          </label>
          {suggestedCloud && (
            <p className="hint">
              主機看起來是 {clouds.find((c) => c.value === suggestedCloud)!.label}。
              <button type="button" className="link" onClick={() => applyCloud(suggestedCloud)}>
                套用建議設定
              </button>
            </p>
          )}
          {p.ssl.cloud && <p className="hint">{clouds.find((c) => c.value === p.ssl.cloud)?.hint}</p>}
          <label>
            模式
            <select value={p.ssl.mode} onChange={(e) => setSsl({ mode: e.target.value as SslMode })}>
              {SSL_MODES.map((m) => (
                <option key={m.value} value={m.value}>
                  {m.label}
                </option>
              ))}
            </select>
          </label>
          {p.ssl.mode !== "disabled" && (
            <>
              <label>
                CA 憑證路徑
                <div className="input-with-button">
                  <input
                    value={p.ssl.ca_path ?? ""}
                    placeholder="/path/to/ca.pem（不填則使用內建的公開根憑證）"
                    onChange={(e) => setSsl({ ca_path: e.target.value })}
                  />
                  <button type="button" className="small" onClick={() => pickFile("ca_path")}>
                    選擇…
                  </button>
                </div>
              </label>
              <label>
                用戶端憑證路徑（選填）
                <div className="input-with-button">
                  <input value={p.ssl.cert_path ?? ""} onChange={(e) => setSsl({ cert_path: e.target.value })} />
                  <button type="button" className="small" onClick={() => pickFile("cert_path")}>
                    選擇…
                  </button>
                </div>
              </label>
              <label>
                用戶端私鑰路徑（選填）
                <div className="input-with-button">
                  <input value={p.ssl.key_path ?? ""} onChange={(e) => setSsl({ key_path: e.target.value })} />
                  <button type="button" className="small" onClick={() => pickFile("key_path")}>
                    選擇…
                  </button>
                </div>
              </label>
            </>
          )}
        </div>
      )}

      {tab === "ssh" && (
        <div className="fields">
          <label className="check">
            <input
              type="checkbox"
              checked={!!p.ssh}
              onChange={(e) =>
                set({
                  ssh: e.target.checked
                    ? { host: "", port: 22, user: "", auth: { method: "key", key_path: "~/.ssh/id_ed25519" } }
                    : null,
                })
              }
            />
            透過 SSH 跳板機連線
          </label>
          {p.ssh && (
            <>
              <p className="hint">
                上方「主機」與「埠號」是從跳板機看出去的{redis ? " Redis " : "資料庫"}位址，例如{" "}
                {redis ? "127.0.0.1:6379 或 ElastiCache 的 endpoint" : pg ? "127.0.0.1:5432 或 RDS 的 endpoint" : "127.0.0.1:3306"}。使用 TLS 時會用這個主機名稱驗證憑證。
              </p>
              <div className="row">
                {p.iap ? (
                  <div className="field-group grow">
                    <span>SSH 主機</span>
                    <span className="field-note">
                      經由 GCP IAP 連到 VM「{p.iap.instance || "（未填）"}」的 SSH，到「GCP IAP」頁修改。
                    </span>
                  </div>
                ) : (
                <label className="grow">
                  SSH 主機
                  <input required value={p.ssh.host} onChange={(e) => setSsh({ host: e.target.value })} />
                </label>
                )}
                <label className="port">
                  埠號
                  <input
                    type="number"
                    value={p.ssh.port}
                    onChange={(e) => setSsh({ port: Number(e.target.value) })}
                  />
                </label>
              </div>
              <label>
                SSH 使用者
                <input required value={p.ssh.user} onChange={(e) => setSsh({ user: e.target.value })} />
              </label>
              <label>
                驗證方式
                <select
                  value={p.ssh.auth.method}
                  onChange={(e) =>
                    setAuth(
                      e.target.value === "password"
                        ? { method: "password", password: "" }
                        : { method: "key", key_path: "~/.ssh/id_ed25519" },
                    )
                  }
                >
                  <option value="key">私鑰</option>
                  <option value="password">密碼</option>
                </select>
              </label>
              {p.ssh.auth.method === "password" ? (
                <label>
                  SSH 密碼
                  <input
                    type="password"
                    value={p.ssh.auth.password}
                    onChange={(e) => setAuth({ method: "password", password: e.target.value })}
                  />
                  {keptNote("ssh_password")}
                </label>
              ) : (
                <>
                  <label>
                    私鑰路徑
                    <input
                      value={p.ssh.auth.key_path}
                      onChange={(e) =>
                        setAuth({ ...(p.ssh!.auth as Extract<SshAuth, { method: "key" }>), key_path: e.target.value })
                      }
                    />
                  </label>
                  <label>
                    私鑰密碼（選填）
                    <input
                      type="password"
                      value={p.ssh.auth.passphrase ?? ""}
                      onChange={(e) =>
                        setAuth({ ...(p.ssh!.auth as Extract<SshAuth, { method: "key" }>), passphrase: e.target.value })
                      }
                    />
                    {keptNote("passphrase")}
                  </label>
                </>
              )}
              <label className="check">
                <input
                  type="checkbox"
                  checked={viaSocket}
                  onChange={(e) =>
                    setP((old) =>
                      old.ssh
                        ? {
                            ...old,
                            host: e.target.checked ? "localhost" : old.host,
                            ssh: { ...old.ssh, socket_path: e.target.checked ? defaultSocket : null },
                          }
                        : old,
                    )
                  }
                />
                改連跳板機上的 socket 檔
              </label>
              {viaSocket && (
                <label>
                  Socket 檔路徑
                  <input
                    required
                    value={p.ssh.socket_path ?? ""}
                    placeholder={defaultSocket}
                    onChange={(e) => setSsh({ socket_path: e.target.value })}
                  />
                  <span className="field-note">
                    {redis
                      ? "Redis 的 unixsocket 設定。"
                      : "帳號只開放 localhost（例如 'user'@'localhost'）時用這個：伺服器會把連線當成本機登入。MariaDB / MySQL 預設是 /run/mysqld/mysqld.sock 或 /var/run/mysqld/mysqld.sock。"}
                  </span>
                </label>
              )}
              <div className="fingerprint">
                主機金鑰指紋：
                {p.ssh.known_host_fingerprint ? (
                  <>
                    <code>{p.ssh.known_host_fingerprint}</code>
                    <button type="button" className="link" onClick={() => setSsh({ known_host_fingerprint: null })}>
                      清除
                    </button>
                  </>
                ) : (
                  <span>尚未記錄，第一次連線時會自動記住</span>
                )}
              </div>
            </>
          )}
        </div>
      )}

      {tab === "iap" && (
        <div className="fields">
          <label className="check">
            <input
              type="checkbox"
              checked={!!p.iap}
              onChange={(e) =>
                setP((old) => {
                  if (!e.target.checked) return { ...old, iap: null };
                  const iap: IapConfig = { instance: "", zone: "", project: "", gcloud_path: null };
                  return old.ssh ? { ...old, iap, ssh: { ...old.ssh, host: "" } } : { ...old, iap, host: "" };
                })
              }
            />
            透過 GCP IAP 通道連線（Compute Engine VM）
          </label>
          {p.iap && (
            <>
              <p className="hint">
                連線時 app 會在背景執行 <code>gcloud compute start-iap-tunnel</code>，斷線時自動關閉，不用自己開終端機。
                {p.ssh
                  ? `有開「SSH 通道」，所以 IAP 會連到 VM 的 SSH 埠（${p.ssh.port}），再從 VM 連到「一般」頁的主機和埠號，例如 Cloud SQL 的私人 IP。`
                  : `${redis ? "Redis" : "資料庫"}要裝在這台 VM 上，「一般」頁的埠號就是 VM 上的埠（${redis ? "通常 6379" : "通常 3306"}）。如果要經由 VM 再連到別台主機，請同時開「SSH 通道」。`}
              </p>
              <label>
                VM 執行個體名稱
                <input
                  required
                  value={p.iap.instance}
                  placeholder="my-db-vm"
                  onChange={(e) => setIap({ instance: e.target.value })}
                />
              </label>
              <div className="row">
                <label className="grow">
                  Zone
                  <input
                    value={p.iap.zone}
                    placeholder="asia-east1-b（空白則用 gcloud 預設值）"
                    onChange={(e) => setIap({ zone: e.target.value })}
                  />
                </label>
                <label className="grow">
                  專案 ID
                  <input
                    value={p.iap.project}
                    placeholder="空白則用 gcloud 預設專案"
                    onChange={(e) => setIap({ project: e.target.value })}
                  />
                </label>
              </div>
              <label>
                gcloud 路徑（選填）
                <input
                  value={p.iap.gcloud_path ?? ""}
                  placeholder="空白則自動尋找，例如 /opt/homebrew/bin/gcloud"
                  onChange={(e) => setIap({ gcloud_path: e.target.value || null })}
                />
                <span className="field-note">找不到 gcloud 時，在終端機執行 which gcloud，把結果貼在這裡。</span>
              </label>
              <p className="hint">
                需要先在終端機執行過 <code>gcloud auth login</code>，帳號要有「IAP-secured Tunnel User」角色，VM 的防火牆要允許
                35.235.240.0/20 連到{p.ssh ? " SSH 埠" : "該埠"}。
              </p>
            </>
          )}
        </div>
      )}

      {status && <div className={status.ok ? "status ok" : "status bad"}>{status.text}</div>}

      <div className="actions">
        {onDelete && (
          <button type="button" className="danger" onClick={onDelete}>
            刪除
          </button>
        )}
        <span className="spacer" />
        <button type="button" onClick={test} disabled={busy}>
          {busy ? "測試中…" : "測試連線"}
        </button>
        <button type="button" onClick={onCancel}>
          取消
        </button>
        <button type="submit" className="primary">
          儲存
        </button>
      </div>
    </form>
  );
}
