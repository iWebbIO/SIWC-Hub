import { useState } from "react";
import { Check, Copy } from "lucide-react";
import { Dialog } from "./Dialog";

interface ConnectModalProps {
  baseUrl: string;
  apiKey: string;
  defaultModel: string;
  onClose: () => void;
}

type Tab = "python" | "typescript" | "curl" | "env";

export function ConnectModal({ baseUrl, apiKey, defaultModel, onClose }: ConnectModalProps) {
  const [tab, setTab] = useState<Tab>("python");
  const [status, setStatus] = useState("");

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
    try {
      await navigator.clipboard.writeText(snippets[tab]);
      setStatus("Copied");
    } catch {
      setStatus("Copy failed");
    }
    setTimeout(() => setStatus(""), 1600);
  };

  return (
    <Dialog title="Connect a client" onClose={onClose} wide>
      <div className="snippet-controls">
        <div className="segmented" role="group" aria-label="Code example">
          {(["python", "typescript", "curl", "env"] as Tab[]).map((t) => (
            <button
              key={t}
              aria-pressed={tab === t}
              onClick={() => {
                setTab(t);
                setStatus("");
              }}
            >
              {t === "env" ? "Env Vars" : t === "curl" ? "cURL" : t[0].toUpperCase() + t.slice(1)}
            </button>
          ))}
        </div>

        <button onClick={handleCopy}>
          {status === "Copied" ? <Check size={14} /> : <Copy size={14} />}
          {status || "Copy snippet"}
        </button>
      </div>

      <pre>{snippets[tab].replace(apiKey, "••••••••••••")}</pre>
      <p>Copy snippet includes your local API key.</p>
    </Dialog>
  );
}
