import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  ActivityIndicator,
  Image,
  KeyboardAvoidingView,
  Platform,
  Pressable,
  RefreshControl,
  SafeAreaView,
  ScrollView,
  StyleSheet,
  Text,
  TextInput,
  View,
} from "react-native";
import { StatusBar } from "expo-status-bar";
import { fetch as expoFetch } from "expo/fetch";
import * as Notifications from "expo-notifications";
import { LeftspinClient, Session } from "leftspin-client";

// ── config ────────────────────────────────────────────────────────────────────
const API_URL = process.env.EXPO_PUBLIC_HARNESS_URL ?? "http://localhost:8080";

type DemoApp = { slug: string; name: string; key: string; accent: string; blurb: string };

const APPS: DemoApp[] = [
  {
    slug: "luma-studio",
    name: "Luma Studio",
    key: process.env.EXPO_PUBLIC_APP_KEY_LUMA_STUDIO ?? "",
    accent: "#FF8A3D",
    blurb: "Tier 3 — durable media jobs with an approval gate",
  },
  {
    slug: "nova-chat",
    name: "Nova",
    key: process.env.EXPO_PUBLIC_APP_KEY_NOVA_CHAT ?? "",
    accent: "#56D9FF",
    blurb: "Tier 2 — streaming assistant with per-user memory",
  },
];

const C = {
  bg: "#0B0D12",
  card: "#141821",
  cardAlt: "#1B2029",
  line: "#232A36",
  text: "#EDF1F7",
  dim: "#8D97A8",
  good: "#4ADE80",
  warn: "#FBBF24",
  bad: "#F87171",
  accent: "#FF8A3D",
};

// ── notifications (push stand-in in the sandbox) ──────────────────────────────
try {
  Notifications.setNotificationHandler({
    handleNotification: async () => ({
      shouldShowBanner: true,
      shouldShowList: true,
      shouldPlaySound: false,
      shouldSetBadge: false,
    }),
  });
} catch {}

async function primeNotifications() {
  try {
    await Notifications.requestPermissionsAsync();
  } catch {}
}

/**
 * Expo Push Service token (free, fans out to APNs/FCM — no certificates).
 * Not available in Expo Go on a simulator, so failure is expected and ignored;
 * a dev build or TestFlight binary gets a real token.
 */
async function registerPush(session: Session) {
  try {
    const token = await Notifications.getExpoPushTokenAsync();
    await session.registerDevice(Platform.OS === "ios" ? "ios" : "android", token.data);
  } catch {
    /* simulator / Expo Go: inbox + SSE still deliver the notification */
  }
}
function notifyNow(title: string, body: string) {
  try {
    Notifications.scheduleNotificationAsync({ content: { title, body }, trigger: null });
  } catch {}
}

// ── helpers ───────────────────────────────────────────────────────────────────
const money = (micros: number) => `$${(micros / 1_000_000).toFixed(4)}`;
const statusColor = (s: string) =>
  s === "completed" ? C.good : s === "failed" ? C.bad : s === "waiting" ? C.warn : C.dim;

function Pill({ label, color = C.dim }: { label: string; color?: string }) {
  return (
    <View style={[styles.pill, { borderColor: color + "55" }]}>
      <Text style={[styles.pillText, { color }]}>{label}</Text>
    </View>
  );
}

function Row({ label, value, mono }: { label: string; value: string; mono?: boolean }) {
  return (
    <View style={styles.row}>
      <Text style={styles.rowLabel}>{label}</Text>
      <Text style={[styles.rowValue, mono && styles.mono]} numberOfLines={1}>
        {value}
      </Text>
    </View>
  );
}

// ── app ───────────────────────────────────────────────────────────────────────
export default function App() {
  const [appIndex, setAppIndex] = useState(0);
  const [userId, setUserId] = useState("demo-user-1");
  const [session, setSession] = useState<Session | null>(null);
  const [connecting, setConnecting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [tab, setTab] = useState<"chat" | "studio" | "activity" | "account">("studio");

  const app = APPS[appIndex];

  const connect = useCallback(async () => {
    setConnecting(true);
    setError(null);
    try {
      const client = new LeftspinClient({
        baseUrl: API_URL,
        appKey: app.key,
        fetchImpl: expoFetch as unknown as typeof fetch,
      });
      const s = await client.session(userId.trim() || "demo-user-1", {
        meta: { platform: Platform.OS, source: "tiktok" },
      });
      setSession(s);
      primeNotifications();
      registerPush(s);
    } catch (e: any) {
      setError(e?.message ?? String(e));
    } finally {
      setConnecting(false);
    }
  }, [app.key, userId]);

  if (!session) {
    return (
      <SafeAreaView style={styles.safe}>
        <StatusBar style="light" />
        <ScrollView contentContainerStyle={styles.connectWrap}>
          <Text style={styles.brand}>leftspin</Text>
          <Text style={styles.tagline}>
            The runtime your AI app would have built anyway — durable jobs, per-user isolation,
            keys kept off the device.
          </Text>

          <Text style={styles.sectionLabel}>Pick an app</Text>
          {APPS.map((a, i) => (
            <Pressable
              key={a.slug}
              onPress={() => setAppIndex(i)}
              style={[
                styles.appCard,
                { borderColor: i === appIndex ? a.accent : C.line },
                i === appIndex && { backgroundColor: a.accent + "10" },
              ]}
            >
              <View style={styles.appDot}>
                <View style={{ width: 10, height: 10, borderRadius: 5, backgroundColor: a.accent }} />
              </View>
              <View style={{ flex: 1 }}>
                <Text style={styles.appName}>{a.name}</Text>
                <Text style={styles.appBlurb}>{a.blurb}</Text>
              </View>
            </Pressable>
          ))}

          <Text style={styles.sectionLabel}>User identity</Text>
          <TextInput
            value={userId}
            onChangeText={setUserId}
            autoCapitalize="none"
            placeholder="demo-user-1"
            placeholderTextColor={C.dim}
            style={styles.input}
          />
          <Text style={styles.hint}>
            Each user id gets its own memory, ledger, and runs. Sign in as two users to see the
            isolation proof.
          </Text>

          {error ? <Text style={styles.error}>{error}</Text> : null}

          <Pressable style={[styles.primary, { backgroundColor: app.accent }]} onPress={connect}>
            {connecting ? (
              <ActivityIndicator color="#101010" />
            ) : (
              <Text style={styles.primaryText}>Connect to {app.name}</Text>
            )}
          </Pressable>

          <Text style={styles.footer}>
            API {API_URL}
            {"\n"}The publishable key in this app cannot call a model provider or read another
            user's data.
          </Text>
        </ScrollView>
      </SafeAreaView>
    );
  }

  return (
    <SafeAreaView style={styles.safe}>
      <StatusBar style="light" />
      <View style={styles.header}>
        <View style={{ flex: 1 }}>
          <Text style={styles.headerTitle}>{session.app.name}</Text>
          <Text style={styles.headerSub}>
            {userId} · {session.runtime.liveLlm ? "live models" : "mock models"} ·{" "}
            {session.runtime.liveMedia ? "live media" : "mock media"}
          </Text>
        </View>
        <Pressable onPress={() => setSession(null)} style={styles.signOut}>
          <Text style={styles.signOutText}>switch</Text>
        </Pressable>
      </View>

      <View style={styles.tabs}>
        {(["chat", "studio", "activity", "account"] as const).map((t) => (
          <Pressable key={t} onPress={() => setTab(t)} style={styles.tab}>
            <Text style={[styles.tabText, tab === t && { color: app.accent }]}>{t}</Text>
            {tab === t ? <View style={[styles.tabBar, { backgroundColor: app.accent }]} /> : null}
          </Pressable>
        ))}
      </View>

      {tab === "chat" ? <ChatTab session={session} accent={app.accent} /> : null}
      {tab === "studio" ? <StudioTab session={session} accent={app.accent} /> : null}
      {tab === "activity" ? <ActivityTab session={session} accent={app.accent} /> : null}
      {tab === "account" ? <AccountTab session={session} accent={app.accent} /> : null}
    </SafeAreaView>
  );
}

// ── chat ──────────────────────────────────────────────────────────────────────
type Msg = { role: "user" | "assistant"; text: string; model?: string; status?: string };

function ChatTab({ session, accent }: { session: Session; accent: string }) {
  const [messages, setMessages] = useState<Msg[]>([]);
  const [input, setInput] = useState("Remember: my name is Omer and I run a coffee app.");
  const [busy, setBusy] = useState(false);
  const [route, setRoute] = useState<string | null>(null);
  const scroll = useRef<any>(null);

  const send = async () => {
    const text = input.trim();
    if (!text || busy) return;
    setInput("");
    setBusy(true);
    setMessages((m) => [...m, { role: "user", text }, { role: "assistant", text: "" }]);

    try {
      for await (const ev of session.chat(text, { clientContext: { source: "tiktok" } })) {
        if (ev.type === "route.selected") setRoute(ev.data.model);
        if (ev.type === "token" && ev.data.delta) {
          setMessages((m) => {
            const copy = [...m];
            const last = copy[copy.length - 1];
            copy[copy.length - 1] = { ...last, text: last.text + ev.data.delta };
            return copy;
          });
        }
        if (ev.type === "step.completed" && ev.data.step === "llm.complete") {
          setMessages((m) => {
            const copy = [...m];
            copy[copy.length - 1] = { ...copy[copy.length - 1], status: "journaled · resumable" };
            return copy;
          });
        }
        scroll.current?.scrollToEnd({ animated: true });
      }
    } catch (e: any) {
      setMessages((m) => [
        ...m,
        { role: "assistant", text: `error: ${e?.message ?? e}`, status: "failed" },
      ]);
    } finally {
      setBusy(false);
    }
  };

  return (
    <KeyboardAvoidingView
      style={{ flex: 1 }}
      behavior={Platform.OS === "ios" ? "padding" : undefined}
      keyboardVerticalOffset={90}
    >
      <ScrollView ref={scroll} contentContainerStyle={styles.chatWrap}>
        <View style={styles.callout}>
          <Text style={styles.calloutTitle}>Memory is per-user and server-side</Text>
          <Text style={styles.calloutBody}>
            Say your name, close the app, come back — the runtime still knows. Try a second user id
            to see it stay empty.
          </Text>
        </View>

        {messages.length === 0 ? (
          <Text style={styles.empty}>Ask something. Tokens stream from the runtime, not the device.</Text>
        ) : null}

        {messages.map((m, i) => (
          <View
            key={i}
            style={[
              styles.bubble,
              m.role === "user"
                ? { alignSelf: "flex-end", backgroundColor: accent + "22", borderColor: accent + "44" }
                : { alignSelf: "flex-start", backgroundColor: C.card, borderColor: C.line },
            ]}
          >
            <Text style={styles.bubbleText}>{m.text || "…"}</Text>
            {m.status ? <Text style={styles.bubbleMeta}>{m.status}</Text> : null}
          </View>
        ))}
        {route ? <Text style={styles.route}>routed to {route}</Text> : null}
      </ScrollView>

      <View style={styles.composer}>
        <TextInput
          value={input}
          onChangeText={setInput}
          placeholder="Message…"
          placeholderTextColor={C.dim}
          style={[styles.input, { flex: 1, marginBottom: 0 }]}
          multiline
        />
        <Pressable
          onPress={send}
          disabled={busy}
          style={[styles.sendBtn, { backgroundColor: busy ? C.cardAlt : accent }]}
        >
          {busy ? <ActivityIndicator color={C.dim} /> : <Text style={styles.sendText}>↑</Text>}
        </Pressable>
      </View>
    </KeyboardAvoidingView>
  );
}

// ── studio (durable job + approval gate) ──────────────────────────────────────
type StudioState = {
  runId: string | null;
  status: string;
  percent: number;
  note: string;
  artifacts: { id: string; url?: string }[];
  approval: any | null;
  sideEffects: number;
  events: { seq: number; type: string; data: any }[];
  published: boolean | null;
};

const initialStudio: StudioState = {
  runId: null,
  status: "idle",
  percent: 0,
  note: "",
  artifacts: [],
  approval: null,
  sideEffects: 0,
  events: [],
  published: null,
};

function StudioTab({ session, accent }: { session: Session; accent: string }) {
  const [prompt, setPrompt] = useState("editorial poster for a coffee subscription, warm light");
  const [s, setS] = useState<StudioState>(initialStudio);
  const [busy, setBusy] = useState(false);

  const start = async () => {
    setBusy(true);
    setS({ ...initialStudio, status: "queued" });
    try {
      const run = await session.createRun("studio_job", { prompt });
      setS((prev) => ({ ...prev, runId: run.runId, status: "queued" }));

      let key = 0;
      for await (const ev of session.streamRun(run.runId)) {
        if (ev.type === "stream.end") continue;
        key += 1;
        const entry = { ...ev, key };
        setS((prev) => ({
          ...prev,
          // idempotent append: a reconnect replays the journal, do not duplicate
          events: prev.events.some((x) => x.seq === ev.seq && x.type === ev.type)
            ? prev.events
            : [...prev.events, entry].slice(-60),
        }));
        if (ev.type === "run.progress") {
          setS((prev) => ({ ...prev, percent: ev.data.percent ?? prev.percent, note: ev.data.note ?? prev.note }));
        }
        if (ev.type === "artifact.created") {
          setS((prev) => ({
            ...prev,
            artifacts: prev.artifacts.some((a) => a.id === ev.data.artifact_id)
              ? prev.artifacts
              : [...prev.artifacts, { id: ev.data.artifact_id, url: ev.data.url }],
            percent: Math.max(prev.percent, 45),
          }));
        }
        if (ev.type === "run.needs_input") {
          setS((prev) => ({ ...prev, status: "waiting", approval: ev.data, percent: 80, note: "waiting for you" }));
          notifyNow("Ready for your approval", "Your studio job finished rendering and needs a yes/no.");
        }
        if (ev.type === "run.waiting") {
          setS((prev) => ({ ...prev, status: "waiting" }));
        }
        if (ev.type === "side_effect.applied") {
          setS((prev) => ({ ...prev, sideEffects: prev.sideEffects + 1 }));
        }
        if (ev.type === "run.completed") {
          const out = ev.data.output ?? {};
          setS((prev) => ({
            ...prev,
            status: "completed",
            percent: 100,
            note: "published",
            published: out.published ?? null,
            approval: null,
          }));
          notifyNow("Studio job complete", out.published ? "Your renders are live." : "The job finished without publishing.");
        }
        if (ev.type === "run.failed") {
          setS((prev) => ({ ...prev, status: "failed", note: ev.data.error ?? "failed" }));
        }
      }
    } catch (e: any) {
      setS((prev) => ({ ...prev, status: "failed", note: e?.message ?? String(e) }));
    } finally {
      setBusy(false);
    }
  };

  const decide = async (decision: "approve" | "reject") => {
    if (!s.runId || !s.approval) return;
    await session.approve(s.runId, s.approval.approval_id, decision);
    setS((prev) => ({ ...prev, approval: null, status: "running", note: decision === "approve" ? "publishing…" : "rejecting…" }));
  };

  const refresh = async () => {
    if (!s.runId) return;
    const d = await session.getRun(s.runId);
    setS((prev) => ({
      ...prev,
      status: d.run.status,
      artifacts: d.artifacts.map((a) => ({ id: a.id, url: (d.run.output?.images ?? []).find((i: any) => i.artifact_id === a.id)?.url })),
      sideEffects: d.sideEffects.length,
    }));
  };

  return (
    <ScrollView contentContainerStyle={styles.tabWrap}>
      <View style={styles.callout}>
        <Text style={styles.calloutTitle}>Long job. Close the app. It still finishes.</Text>
        <Text style={styles.calloutBody}>
          Each step is journaled server-side. Kill the worker mid-render and the run resumes from
          the last completed step — then waits for you before publishing.
        </Text>
      </View>

      <TextInput
        value={prompt}
        onChangeText={setPrompt}
        style={[styles.input, { minHeight: 64 }]}
        multiline
        placeholder="Describe the render…"
        placeholderTextColor={C.dim}
      />

      <View style={styles.chipRow}>
        {["editorial poster, warm light", "neon rooftop portrait", "minimal desert arch"].map((p) => (
          <Pressable key={p} onPress={() => setPrompt(p)} style={styles.chip}>
            <Text style={styles.chipText}>{p.split(",")[0]}</Text>
          </Pressable>
        ))}
      </View>

      <Pressable
        onPress={start}
        disabled={busy}
        style={[styles.primary, { backgroundColor: busy ? C.cardAlt : accent, marginTop: 14 }]}
      >
        <Text style={[styles.primaryText, busy && { color: C.dim }]}>
          {busy ? (s.status === "waiting" ? "waiting for you…" : "job running…") : "Start durable render"}
        </Text>
      </Pressable>

      {s.runId ? (
        <View style={styles.card}>
          <View style={styles.cardHead}>
            <Text style={styles.cardTitle}>Run</Text>
            <Pill label={s.status} color={statusColor(s.status)} />
          </View>
          <Text style={styles.mono} numberOfLines={1}>
            {s.runId}
          </Text>

          <View style={styles.progressTrack}>
            <View style={[styles.progressFill, { width: `${Math.max(3, s.percent)}%`, backgroundColor: accent }]} />
          </View>
          <Text style={styles.hint}>{s.note || "…"}</Text>

          {s.approval ? (
            <View style={styles.approvalCard}>
              <Text style={styles.cardTitle}>{s.approval.payload?.title ?? "Approval needed"}</Text>
              <Text style={styles.hint}>{s.approval.payload?.summary}</Text>
              <View style={styles.approvalActions}>
                <Pressable style={[styles.btn, { backgroundColor: accent }]} onPress={() => decide("approve")}>
                  <Text style={[styles.btnText, { color: "#101010" }]}>Publish</Text>
                </Pressable>
                <Pressable style={[styles.btn, styles.btnGhost]} onPress={() => decide("reject")}>
                  <Text style={styles.btnText}>Reject</Text>
                </Pressable>
              </View>
              <Text style={styles.hint}>
                The publish step has not run. Nothing irreversible happens without this tap.
              </Text>
            </View>
          ) : null}

          {s.artifacts.length ? (
            <View style={styles.grid}>
              {s.artifacts.map((a) => (
                <View key={a.id} style={styles.gridItem}>
                  {a.url ? (
                    <Image source={{ uri: a.url }} style={styles.gridImage} resizeMode="cover" />
                  ) : (
                    <View style={[styles.gridImage, { backgroundColor: C.cardAlt }]} />
                  )}
                  <Text style={styles.artifactMeta}>artifact · S3</Text>
                </View>
              ))}
            </View>
          ) : null}

          <Row label="side effects applied" value={String(s.sideEffects)} />
          <Row label="events journaled" value={String(s.events.length)} />

          <Pressable style={[styles.btn, styles.btnGhost, { marginTop: 10 }]} onPress={refresh}>
            <Text style={styles.btnText}>Re-fetch from server</Text>
          </Pressable>
        </View>
      ) : null}

      {s.events.length ? (
        <View style={styles.card}>
          <Text style={styles.cardTitle}>Live journal</Text>
          {s.events.slice(-12).map((e: any) => (
            <View key={e.key} style={styles.eventRow}>
              <Text style={styles.eventSeq}>{e.seq}</Text>
              <Text style={styles.eventType}>{e.type}</Text>
            </View>
          ))}
        </View>
      ) : null}
    </ScrollView>
  );
}

// ── activity ──────────────────────────────────────────────────────────────────
function ActivityTab({ session, accent }: { session: Session; accent: string }) {
  const [runs, setRuns] = useState<any[]>([]);
  const [open, setOpen] = useState<string | null>(null);
  const [detail, setDetail] = useState<any>(null);
  const [refreshing, setRefreshing] = useState(false);

  const load = useCallback(async () => {
    setRefreshing(true);
    try {
      setRuns(await session.listRuns());
    } finally {
      setRefreshing(false);
    }
  }, [session]);

  useEffect(() => {
    load();
  }, [load]);

  const openRun = async (id: string) => {
    if (open === id) {
      setOpen(null);
      setDetail(null);
      return;
    }
    setOpen(id);
    setDetail(await session.getRun(id));
  };

  return (
    <ScrollView
      contentContainerStyle={styles.tabWrap}
      refreshControl={<RefreshControl refreshing={refreshing} onRefresh={load} tintColor={C.dim} />}
    >
      <Text style={styles.sectionLabel}>Your runs</Text>
      {runs.length === 0 ? <Text style={styles.empty}>No runs yet.</Text> : null}
      {runs.map((r) => (
        <Pressable key={r.id} style={styles.card} onPress={() => openRun(r.id)}>
          <View style={styles.cardHead}>
            <Text style={styles.cardTitle}>{r.workflow}</Text>
            <Pill label={r.status} color={statusColor(r.status)} />
          </View>
          <Text style={styles.hint} numberOfLines={2}>
            {r.summary || r.id}
          </Text>
          <View style={styles.metaRow}>
            <Text style={styles.metaText}>{money(r.costMicros ?? 0)}</Text>
            <Text style={styles.metaText}>{new Date(r.createdAt).toLocaleTimeString()}</Text>
          </View>

          {open === r.id && detail ? (
            <View style={{ marginTop: 10 }}>
              <Text style={styles.sectionLabel}>journal</Text>
              {detail.steps.map((st: any) => (
                <View key={st.name} style={styles.stepRow}>
                  <View style={[styles.stepDot, { backgroundColor: statusColor(st.status) }]} />
                  <Text style={styles.stepName}>{st.name}</Text>
                  <Text style={styles.stepMeta}>
                    {st.status}
                    {st.attempt > 1 ? ` · attempt ${st.attempt}` : ""}
                  </Text>
                </View>
              ))}
              <Text style={styles.hint}>
                {detail.sideEffects.length} irreversible action(s) · {detail.artifacts.length} artifact(s)
              </Text>
            </View>
          ) : null}
        </Pressable>
      ))}
    </ScrollView>
  );
}

// ── account ───────────────────────────────────────────────────────────────────
function AccountTab({ session, accent }: { session: Session; accent: string }) {
  const [usage, setUsage] = useState<any>(null);
  const [ledger, setLedger] = useState<any>(null);
  const [memories, setMemories] = useState<any[]>([]);
  const [signalResult, setSignalResult] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const load = useCallback(async () => {
    const [u, l, m] = await Promise.all([
      session.usage("month"),
      session.ledger({ verify: true, limit: 25 }),
      session.memory(),
    ]);
    setUsage(u);
    setLedger(l);
    setMemories(m);
  }, [session]);

  useEffect(() => {
    load();
  }, [load]);

  const fireEvent = async () => {
    setBusy(true);
    try {
      const r = await session.emitEvent("first_render_completed", { value: 4.99, currency: "USD" });
      setSignalResult(r.deduplicated ? "duplicate ignored (dedup)" : "accepted → outbox");
      await load();
    } finally {
      setBusy(false);
    }
  };

  const spend = usage?.app?.spendMicros ?? 0;
  const limit = usage?.app?.limits?.monthly_credits_micros ?? 0;

  return (
    <ScrollView contentContainerStyle={styles.tabWrap}>
      <View style={styles.callout}>
        <Text style={styles.calloutTitle}>Proof, not claims</Text>
        <Text style={styles.calloutBody}>
          Billing counts protected users, the ledger is a hash chain, and conversion events are
          deduplicated server-side.
        </Text>
      </View>

      <View style={styles.card}>
        <Text style={styles.cardTitle}>Usage this month</Text>
        <Row label="protected users" value={String(usage?.app?.protectedUsers ?? "—")} />
        <Row label="app spend" value={`${money(spend)} of ${money(limit)}`} />
        <View style={styles.progressTrack}>
          <View
            style={[
              styles.progressFill,
              { width: `${limit ? Math.min(100, (spend / limit) * 100) : 0}%`, backgroundColor: accent },
            ]}
          />
        </View>
        {(usage?.user?.byKind ?? []).map((k: any) => (
          <Row key={k.kind} label={k.kind} value={`${k.quantity.toFixed?.(0) ?? k.quantity} · ${money(k.costMicros)}`} />
        ))}
      </View>

      <View style={styles.card}>
        <View style={styles.cardHead}>
          <Text style={styles.cardTitle}>Audit ledger</Text>
          <Pill
            label={ledger?.verification?.valid ? "chain valid" : "unverified"}
            color={ledger?.verification?.valid ? C.good : C.warn}
          />
        </View>
        {(ledger?.entries ?? []).slice(0, 8).map((e: any, i: number) => (
          <View key={i} style={styles.eventRow}>
            <Text style={styles.eventType}>{e.action}</Text>
            <Text style={styles.eventSeq}>{e.actor}</Text>
          </View>
        ))}
        <Text style={styles.hint}>
          {ledger?.verification?.checked ?? 0} links verified · append-only (Postgres refuses
          updates/deletes)
        </Text>
      </View>

      <View style={styles.card}>
        <Text style={styles.cardTitle}>Memory</Text>
        {memories.length === 0 ? (
          <Text style={styles.hint}>Empty — nothing written for this user yet.</Text>
        ) : (
          memories.slice(0, 5).map((m) => (
            <Row key={m.key} label={m.key} value={String(m.value).slice(0, 42)} />
          ))
        )}
      </View>

      <View style={styles.card}>
        <Text style={styles.cardTitle}>Conversion signal</Text>
        <Text style={styles.hint}>
          Emits a server-side event into the outbox, shaped for Meta CAPI. Fire it twice: the
          second is deduplicated.
        </Text>
        <Pressable style={[styles.btn, { backgroundColor: accent, marginTop: 10 }]} onPress={fireEvent} disabled={busy}>
          <Text style={[styles.btnText, { color: "#101010" }]}>Fire first_render_completed</Text>
        </Pressable>
        {signalResult ? <Text style={styles.hint}>{signalResult}</Text> : null}
      </View>

      <View style={styles.card}>
        <Text style={styles.cardTitle}>Identity</Text>
        <Row label="user id" value={session.user.id} mono />
        <Row label="external id" value={session.user.externalId} />
        <Row label="app" value={`${session.app.name} (${session.app.slug})`} />
        <Row label="llm" value={session.runtime.llmProvider} />
        <Row label="media" value={session.runtime.mediaProvider} />
      </View>
    </ScrollView>
  );
}

// ── styles ────────────────────────────────────────────────────────────────────
const styles = StyleSheet.create({
  safe: { flex: 1, backgroundColor: C.bg },
  connectWrap: { padding: 22, paddingBottom: 60 },
  brand: { color: C.text, fontSize: 34, fontWeight: "700", letterSpacing: -1.2, marginTop: 18 },
  tagline: { color: C.dim, fontSize: 14, lineHeight: 21, marginTop: 6, marginBottom: 22 },
  sectionLabel: {
    color: C.dim,
    fontSize: 11,
    textTransform: "uppercase",
    letterSpacing: 1.2,
    marginTop: 18,
    marginBottom: 8,
  },
  appCard: {
    flexDirection: "row",
    alignItems: "center",
    borderWidth: 1,
    borderRadius: 14,
    padding: 14,
    marginBottom: 10,
    backgroundColor: C.card,
  },
  appDot: { marginRight: 12 },
  appName: { color: C.text, fontSize: 15, fontWeight: "600" },
  appBlurb: { color: C.dim, fontSize: 12, marginTop: 2 },
  input: {
    backgroundColor: C.card,
    borderColor: C.line,
    borderWidth: 1,
    borderRadius: 12,
    color: C.text,
    paddingHorizontal: 14,
    paddingVertical: 12,
    fontSize: 15,
    marginBottom: 8,
  },
  hint: { color: C.dim, fontSize: 12, lineHeight: 17, marginTop: 6 },
  error: { color: C.bad, fontSize: 13, marginTop: 8 },
  primary: { borderRadius: 14, paddingVertical: 15, alignItems: "center", marginTop: 18 },
  primaryText: { color: "#101010", fontWeight: "700", fontSize: 15 },
  footer: { color: C.dim, fontSize: 11, marginTop: 26, lineHeight: 16 },
  header: {
    flexDirection: "row",
    alignItems: "center",
    paddingHorizontal: 18,
    paddingTop: 6,
    paddingBottom: 12,
    borderBottomColor: C.line,
    borderBottomWidth: 1,
  },
  headerTitle: { color: C.text, fontSize: 18, fontWeight: "700" },
  headerSub: { color: C.dim, fontSize: 11, marginTop: 2 },
  signOut: { paddingHorizontal: 10, paddingVertical: 6 },
  signOutText: { color: C.dim, fontSize: 12 },
  tabs: { flexDirection: "row", paddingHorizontal: 10, borderBottomColor: C.line, borderBottomWidth: 1 },
  tab: { flex: 1, alignItems: "center", paddingTop: 12, paddingBottom: 0 },
  tabText: { color: C.dim, fontSize: 13, fontWeight: "600", textTransform: "capitalize" },
  tabBar: { height: 2, width: 26, borderRadius: 2, marginTop: 8, marginBottom: 0 },
  tabWrap: { padding: 16, paddingBottom: 50 },
  chatWrap: { padding: 16, paddingBottom: 20 },
  callout: {
    backgroundColor: C.cardAlt,
    borderRadius: 14,
    padding: 14,
    borderWidth: 1,
    borderColor: C.line,
    marginBottom: 14,
  },
  calloutTitle: { color: C.text, fontSize: 13, fontWeight: "700", marginBottom: 4 },
  calloutBody: { color: C.dim, fontSize: 12, lineHeight: 18 },
  empty: { color: C.dim, fontSize: 13, textAlign: "center", marginTop: 24 },
  bubble: { borderWidth: 1, borderRadius: 16, padding: 12, marginBottom: 10, maxWidth: "88%" },
  bubbleText: { color: C.text, fontSize: 14, lineHeight: 20 },
  bubbleMeta: { color: C.dim, fontSize: 10, marginTop: 6 },
  route: { color: C.dim, fontSize: 10, textAlign: "right", marginTop: 4 },
  composer: { flexDirection: "row", alignItems: "flex-end", padding: 12, borderTopColor: C.line, borderTopWidth: 1 },
  sendBtn: { width: 44, height: 44, borderRadius: 22, alignItems: "center", justifyContent: "center", marginLeft: 8 },
  sendText: { color: "#101010", fontSize: 20, fontWeight: "800" },
  chipRow: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  chip: { borderColor: C.line, borderWidth: 1, borderRadius: 20, paddingHorizontal: 12, paddingVertical: 6, marginRight: 8, marginTop: 8 },
  chipText: { color: C.dim, fontSize: 11 },
  card: { backgroundColor: C.card, borderRadius: 14, borderWidth: 1, borderColor: C.line, padding: 14, marginTop: 14 },
  cardHead: { flexDirection: "row", justifyContent: "space-between", alignItems: "center", marginBottom: 6 },
  cardTitle: { color: C.text, fontSize: 13, fontWeight: "700" },
  progressTrack: { height: 4, borderRadius: 2, backgroundColor: C.cardAlt, overflow: "hidden", marginTop: 10 },
  progressFill: { height: 4, borderRadius: 2 },
  approvalCard: { backgroundColor: C.cardAlt, borderRadius: 12, padding: 12, marginTop: 12, borderWidth: 1, borderColor: C.warn + "55" },
  approvalActions: { flexDirection: "row", gap: 10, marginTop: 10 },
  btn: { paddingHorizontal: 16, paddingVertical: 10, borderRadius: 10, alignItems: "center", justifyContent: "center", flex: 1 },
  btnGhost: { backgroundColor: "transparent", borderWidth: 1, borderColor: C.line },
  btnText: { color: C.text, fontSize: 13, fontWeight: "600" },
  grid: { flexDirection: "row", flexWrap: "wrap", gap: 10, marginTop: 12 },
  gridItem: { width: "47%" },
  gridImage: { width: "100%", aspectRatio: 0.8, borderRadius: 10, backgroundColor: C.cardAlt },
  artifactMeta: { color: C.dim, fontSize: 10, marginTop: 4 },
  row: { flexDirection: "row", justifyContent: "space-between", alignItems: "center", paddingVertical: 6, borderBottomColor: C.line, borderBottomWidth: StyleSheet.hairlineWidth },
  rowLabel: { color: C.dim, fontSize: 12 },
  rowValue: { color: C.text, fontSize: 12, maxWidth: "60%", textAlign: "right" },
  mono: { fontFamily: Platform.select({ ios: "Menlo", android: "monospace" }), fontSize: 11 },
  eventRow: { flexDirection: "row", alignItems: "center", paddingVertical: 4 },
  eventSeq: { color: C.dim, fontSize: 10, width: 28 },
  eventType: { color: C.text, fontSize: 11, flex: 1, fontFamily: Platform.select({ ios: "Menlo", android: "monospace" }) },
  metaRow: { flexDirection: "row", justifyContent: "space-between", marginTop: 8 },
  metaText: { color: C.dim, fontSize: 10 },
  stepRow: { flexDirection: "row", alignItems: "center", paddingVertical: 4 },
  stepDot: { width: 6, height: 6, borderRadius: 3, marginRight: 8 },
  stepName: { color: C.text, fontSize: 12, flex: 1 },
  stepMeta: { color: C.dim, fontSize: 10 },
  pill: { borderWidth: 1, borderRadius: 20, paddingHorizontal: 8, paddingVertical: 2 },
  pillText: { fontSize: 10, fontWeight: "600" },
});
