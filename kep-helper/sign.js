"use strict";

const { Box } = require("jkurwa");
const gost89 = require("gost89");

const CMP_SERVERS = [
  "http://acskidd.gov.ua/services/cmp/",
  "http://acsk.privatbank.ua/services/cmp/",
  "http://ca.diia.gov.ua/services/cmp/",
  "http://ca.informjust.ua/services/cmp/",
  "http://uakey.com.ua/services/cmp/",
  "http://cesaris.itsway.kiev.ua/services/cmp/",
  "http://csk.ukrsibbank.com/services/cmp/",
  "http://ca.oschadbank.ua/services/cmp/",
  "http://acsk.treasury.gov.ua/services/cmp/",
  "http://ca.depositsign.com/services/cmp/",
  "http://ca.e-life.com.ua/services/cmp/",
  "http://ca.credit-agricole.ua/services/cmp/"
];

async function readStdin() {
  const chunks = [];
  for await (const chunk of process.stdin) {
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString("utf8");
}

function queryHttp(method, url, headers, payload, cb) {
  const opts = {
    method: method || "POST",
    headers: headers || {},
    signal: AbortSignal.timeout(8000)
  };
  if (payload && opts.method !== "GET" && opts.method !== "HEAD") {
    opts.body = payload;
  }
  const done = (buf, status) => {
    if (typeof cb === "function") cb(buf, status);
  };
  return fetch(url, opts)
    .then(async (resp) => {
      const ab = await resp.arrayBuffer();
      const buf = Buffer.from(ab);
      done(buf, resp.status);
      return buf;
    })
    .catch(() => {
      done(Buffer.alloc(0), 500);
      return Buffer.alloc(0);
    });
}

function extractSubjectInfo(cert) {
  let tin = "";
  let fullName = "";
  try {
    const subj = cert && cert.subject ? cert.subject : {};
    const rawSn = String(subj.serialNumber || subj.DRFO || subj.drfo || "");
    const mTin = rawSn.match(/(\d{10})/);
    if (mTin) tin = mTin[1];
    if (!tin && cert.extension && cert.extension.subjectDirectoryAttributes) {
      const str = JSON.stringify(cert.extension.subjectDirectoryAttributes);
      const m = str.match(/(\d{10})/);
      if (m) tin = m[1];
    }
    fullName = String(subj.commonName || subj.CN || "").trim();
  } catch (_) {}
  return { tin, fullName };
}

function fail(error) {
  process.stdout.write(JSON.stringify({ ok: false, error: String(error || "Unknown error") }));
  process.exit(0);
}

async function main() {
  let req;
  try {
    const raw = await readStdin();
    req = JSON.parse(raw);
  } catch (_) {
    return fail("Invalid JSON input");
  }

  const keyBase64 = String(req.keyBase64 || "").trim();
  const password = String(req.password || "");
  const tinHint = String(req.tinHint || "").trim();
  if (!keyBase64 || !password) {
    return fail("Missing keyBase64 or password");
  }

  let keyBuf;
  try {
    keyBuf = Buffer.from(keyBase64, "base64");
    if (!keyBuf.length) return fail("Empty key buffer");
  } catch (_) {
    return fail("Invalid base64 key");
  }

  let box;
  try {
    box = new Box({
      algo: gost89.compat.algos(),
      query: queryHttp
    });
    box.load({
      keyBuffers: [keyBuf],
      password
    });
  } catch (e) {
    return fail(e && e.message ? e.message : "Failed to decrypt key (wrong password or unsupported format)");
  } finally {
    // Wipe raw key buffer ASAP once loaded into box
    keyBuf.fill(0);
  }

  // If the key container didn't embed certificates (e.g. DPS Key-6.dat), try CMP lookup.
  let hasCompleteKey = Array.isArray(box.keys) && box.keys.some((k) => k && k.priv && k.cert);
  if (!hasCompleteKey) {
    try {
      await box.findCertsCmp(CMP_SERVERS);
    } catch (_) {}
    hasCompleteKey = Array.isArray(box.keys) && box.keys.some((k) => k && k.priv && k.cert);
  }

  if (!hasCompleteKey) {
    return fail("Не знайдено сертифікат для цього ключа (ні всередині файлу, ні через CMP). Спробуй .jks/.pfx або завантаж сертифікат.");
  }

  let keyEntry;
  try {
    keyEntry = box.keyFor("sign");
  } catch (e) {
    keyEntry = box.keys.find((k) => k && k.priv && k.cert);
  }
  if (!keyEntry || !keyEntry.cert) {
    return fail("No signing key-certificate pair found");
  }

  const info = extractSubjectInfo(keyEntry.cert);
  const tin = info.tin || (tinHint.match(/^\d{10}$/) ? tinHint : "");
  if (!tin) {
    return fail("Не вдалося витягнути ІПН (10 цифр) із сертифіката КЕП.");
  }

  let signed;
  try {
    signed = await box.pipe(
      Buffer.from(tin, "utf8"),
      [{ op: "sign", addCert: true, detached: false }],
      {}
    );
  } catch (e) {
    return fail(e && e.message ? e.message : "Failed to sign payload");
  }

  const authHeader = Buffer.from(signed).toString("base64");
  process.stdout.write(
    JSON.stringify({
      ok: true,
      tin,
      fullName: info.fullName,
      authHeader
    })
  );
}

main().catch((e) => fail(e && e.message ? e.message : "Unexpected signer error"));
