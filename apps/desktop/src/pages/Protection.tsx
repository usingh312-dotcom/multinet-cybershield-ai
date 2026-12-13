const protectionFeatures = [
  {
    id: "dns",
    title: "DNS protection",
    description: "Blocks harmful websites and unsafe domains before pages open.",
  },
  {
    id: "phishing",
    title: "Phishing protection",
    description: "Helps warn you about fake sign-in pages and suspicious links.",
  },
  {
    id: "firewall",
    title: "Firewall",
    description: "Controls unwanted incoming connections on your device.",
  },
] as const;

export default function ProtectionPage() {
  return (
    <div className="mx-auto max-w-5xl space-y-6 p-6 md:p-8 text-base text-slate-800">
      <section className="rounded-3xl border border-slate-200 bg-white p-6 md:p-7 shadow-sm">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h1 className="text-2xl font-bold tracking-tight text-slate-900">Protection</h1>
            <p className="mt-1 text-base text-slate-600">
              Online safety features are coming soon and are not active in this build yet.
            </p>
          </div>
          <span className="rounded-full bg-slate-100 px-3.5 py-1 text-sm font-semibold text-slate-600">
            Coming soon
          </span>
        </div>
      </section>

      <section
        aria-label="Protection features"
        className="grid grid-cols-1 gap-5 md:grid-cols-3"
      >
        {protectionFeatures.map((item) => (
          <div
            key={item.id}
            className="flex flex-col justify-between rounded-2xl border border-slate-200 bg-white p-6 shadow-sm"
          >
            <div>
              <div className="flex items-center justify-between gap-2">
                <h2 className="text-lg font-bold text-slate-900">{item.title}</h2>
                <span className="shrink-0 rounded-full bg-slate-100 px-3 py-1 text-xs font-semibold text-slate-600">
                  Coming soon
                </span>
              </div>
              <p className="mt-3 text-base text-slate-600">{item.description}</p>
            </div>
            <p className="mt-5 text-sm text-slate-500">Not active yet</p>
          </div>
        ))}
      </section>
    </div>
  );
}
