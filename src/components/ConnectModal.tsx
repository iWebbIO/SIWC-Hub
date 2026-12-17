import { useState } from "react";
import { Check, Copy, X } from "lucide-react";

interface ConnectModalProps {
  baseUrl: string;
  apiKey: string;
  defaultModel: string;
  onClose: () => void;
}

type Tab = "python" | "typescript" | "curl" | "env";

export function ConnectModal({
  baseUrl,
  apiKey,
  defaultModel,
  onClose,
}: ConnectModalProps) {
  const [tab, setTab] = useState<Tab>("python");
  const [copied, setCopied] = useState(false);

  const snippets: Record<Tab, string> = {
    python: `from openai import OpenAI

client = OpenAI(
    base_url="${baseUrl}",
    api_key="${apiKey}",
)

# Works with Chat Completions or Responses API
res = client.chat.completions.create(
    model="${defaultModel}",
    messages=[{"role": "user", "content": "Hello from SIWC Hub!"}],
)
print(res.choices[0].message.content)`,

    typescript: `import OpenAI from "openai";

const client = new OpenAI({
  baseURL: "${baseUrl}",
  apiKey: "${apiKey}",
});

const res = await client.responses.create({
  model: "${defaultModel}",
  input: [{ role: "user", content: "Hello from SIWC Hub!" }],
});
console.log(res.output_text);`,

    curl: `curl ${baseUrl}/chat/completions \\
  -H "Authorization: Bearer ${apiKey}" \\
  -H "Content-Type: application/json" \\
  -d '{
    "model": "${defaultModel}",
    "messages": [{"role": "user", "content": "Say hello."}]
  }'`,

    env: `# Point any OpenAI-compatible agent or IDE plugin to SIWC Hub
export OPENAI_BASE_URL="${baseUrl}"
export OPENAI_API_KEY="${apiKey}"`,
  };

  const handleCopy = async () => {
    await navigator.clipboard.writeText(snippets[tab]);
    setCopied(true);
    setTimeout(() => setCopied(false), 1600);
  };

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Connect local OpenAI-compatible clients"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="modal">
        <div className="modal-head">
          <h2 className="modal-title">Connect Local API Clients</h2>
          <button
            className="btn-icon"
            onClick={onClose}
            aria-label="Close dialog"
          >
            <X size={16} strokeWidth={1.75} />
          </button>
        </div>

        <div className="modal-body">
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 10 }}>
            <div className="segmented" role="tablist">
              {(["python", "typescript", "curl", "env"] as Tab[]).map((t) => (
                <button
                  key={t}
                  role="tab"
                  aria-selected={tab === t}
                  className={`seg-btn ${tab === t ? "active" : ""}`}
                  onClick={() => setTab(t)}
                >
                  {t === "env" ? "Env Vars" : t === "curl" ? "cURL" : t[0].toUpperCase() + t.slice(1)}
                </button>
              ))}
            </div>

            <button className="btn-quiet" onClick={handleCopy}>
              {copied ? <Check size={14} strokeWidth={1.75} /> : <Copy size={14} strokeWidth={1.75} />}
              {copied ? "Copied" : "Copy snippet"}
            </button>
          </div>

          <pre className="code-block mono">{snippets[tab]}</pre>

          <p style={{ margin: 0, fontSize: 12, color: "var(--text-secondary)" }}>
            SIWC Hub translates <code className="mono">/v1/chat/completions</code> and{" "}
            <code className="mono">/v1/responses</code> into OpenAI&rsquo;s SIWC-OSS contract
            (<code className="mono">store: false</code>, <code className="mono">stream: true</code>) and routes across your connected accounts automatically.
          </p>
        </div>
      </div>
    </div>
  );
}
