// Generates the serde wire model in `src/generated` from the upstream Effect schemas.
//
// Usage (see tools/README.md):
//   node tools/gen-contracts.mjs <upstream-contracts-src-dir> <out-dir>
//
// The generator loads the upstream `packages/contracts` modules, walks each
// exported schema's AST and emits Rust types that match the JSON wire format
// (what `Schema.toCodecJson` encodes), one Rust module per upstream file.
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [srcDir, outDir] = process.argv.slice(2);
if (!srcDir || !outDir) {
  console.error("usage: gen-contracts.mjs <upstream-contracts-src-dir> <out-dir>");
  process.exit(2);
}
const load = (file) => import(pathToFileURL(path.join(srcDir, file)).href);
const Schema = await import(
  pathToFileURL(path.join(srcDir, "../../../node_modules/effect/dist/Schema.js")).href
);

// ---------------------------------------------------------------------------
// Naming helpers
// ---------------------------------------------------------------------------
const RUST_KEYWORDS = new Set(
  "as break const continue crate else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while async await dyn abstract become box do final macro override priv typeof unsized virtual yield try gen".split(
    " ",
  ),
);
const words = (s) =>
  String(s)
    .replace(/([a-z0-9])([A-Z])/g, "$1 $2")
    .replace(/([A-Z]+)([A-Z][a-z])/g, "$1 $2")
    .split(/[^A-Za-z0-9]+/)
    .filter(Boolean);
const pascal = (s) => {
  const out = words(s)
    .map((w) => w[0].toUpperCase() + w.slice(1))
    .join("");
  if (out === "") return "";
  return /^[0-9]/.test(out) ? `N${out}` : out;
};
/** Variant identifiers that would collide with `Self` or the open-union catch-all. */
const variant = (s) => {
  const out = pascal(s);
  if (out === "Self") return "SelfValue";
  if (out === "Unknown") return "UnknownValue";
  return out;
};
const snake = (s) => {
  let out = words(s)
    .map((w) => w.toLowerCase())
    .join("_");
  if (out === "") out = "field";
  if (/^[0-9]/.test(out)) out = `_${out}`;
  if (out === "self" || out === "super" || out === "crate" || out === "Self") return `${out}_`;
  return RUST_KEYWORDS.has(out) ? `r#${out}` : out;
};
const rustStr = (s) => JSON.stringify(String(s)).replace(/\$/g, "$");
const docLines = (text, indent = "") =>
  String(text)
    .split("\n")
    .map((l) => `${indent}/// ${l}`.trimEnd())
    .join("\n");

// ---------------------------------------------------------------------------
// Module/export inventory
// ---------------------------------------------------------------------------
const indexSource = fs.readFileSync(path.join(srcDir, "index.ts"), "utf8");
const files = [...indexSource.matchAll(/export \* from "\.\/([A-Za-z0-9]+)\.ts";/g)].map((m) => m[1]);
for (const extra of fs.readdirSync(srcDir)) {
  const base = extra.replace(/\.ts$/, "");
  if (extra.endsWith(".ts") && !extra.endsWith(".test.ts") && base !== "index" && !files.includes(base)) {
    files.push(base);
  }
}

const warnings = [];
const warn = (msg) => warnings.push(msg);

/** identity key → global Rust name */
const named = new Map();
/** Rust name → true, for uniqueness */
const usedNames = new Set(["Json", "DateTimeUtc", "DurationMillis", "Never", "Void", "EffectOption", "UnknownMember", "BlankIdError", "String", "Vec", "Option", "Box"]);
/** module → array of code blocks */
const moduleCode = new Map();
/** Rust name → module */
const moduleOf = new Map();
let currentModule = "base_schemas";

const emit = (name, code) => {
  if (!moduleCode.has(currentModule)) moduleCode.set(currentModule, []);
  moduleCode.get(currentModule).push(code);
  moduleOf.set(name, currentModule);
};

const uniqueName = (base) => {
  let name = base || "Anonymous";
  let i = 2;
  while (usedNames.has(name)) name = `${base}${i++}`;
  usedNames.add(name);
  return name;
};

const identityKey = (ast) => {
  switch (ast._tag) {
    case "Objects":
      return ast.propertySignatures.length > 0 ? ast.propertySignatures : ast.indexSignatures;
    case "Union":
      return ast.types;
    case "Declaration":
      return ast.annotations?.identifier ? `class:${ast.annotations.identifier}` : undefined;
    default:
      return undefined;
  }
};

const isParsedJson = (ast) =>
  ast._tag === "Declaration" && !ast.annotations?.identifier && !ast.annotations?.representation && "toCodecJson" in (ast.annotations ?? {});
/** The wire-side node of a transformation, or undefined when the type side already is the wire shape. */
const lastEncoding = (ast) => {
  if (!ast.encoding) return undefined;
  const to = ast.encoding[ast.encoding.length - 1].to;
  // Opt-in compact wire forms (`withRecordIdTable`, shell compaction) wrap the plain codec; model the plain shape.
  return isParsedJson(to) ? undefined : to;
};
const brandOf = (ast) => {
  if (ast.annotations?.t3rsBrand) return ast.annotations.t3rsBrand;
  for (const check of [...(ast.checks ?? [])].reverse()) {
    if (check.annotations?.t3rsBrand) return check.annotations.t3rsBrand;
  }
  return undefined;
};
const representationId = (ast) => ast.annotations?.representation?.id;

/** Strips wrappers that do not change the wire shape and resolves suspends. */
const wireNode = (ast) => {
  let node = ast;
  for (let i = 0; i < 32; i++) {
    if (node._tag === "Suspend") {
      node = node.thunk();
      continue;
    }
    const enc = lastEncoding(node);
    if (enc && node._tag === "Declaration" && node.annotations?.identifier) {
      node = enc;
      continue;
    }
    break;
  }
  return node;
};

// ---------------------------------------------------------------------------
// Literal types
// ---------------------------------------------------------------------------
const literalTypes = new Map();
const literalCode = [];
const literalType = (value) => {
  if (literalTypes.has(value)) return literalTypes.get(value);
  const name = uniqueName(`${pascal(value) || "Empty"}Literal`);
  literalTypes.set(value, name);
  literalCode.push(`string_literal!(\n    /// The literal \`${rustStr(value)}\`.\n    ${name} = ${rustStr(value)}\n);`);
  return name;
};

// ---------------------------------------------------------------------------
// Brands
// ---------------------------------------------------------------------------
const brandTypes = new Map();
const brandCode = [];
const brandType = (ast) => {
  const brand = brandOf(ast);
  if (brandTypes.has(brand)) return brandTypes.get(brand);
  const name = uniqueName(pascal(brand));
  brandTypes.set(brand, name);
  if (ast._tag === "String") {
    // A brand over a bare string carries no trimming or non-blank rule.
    const loose = !(ast.checks?.length || ast.encoding?.length);
    brandCode.push(`${loose ? "opaque_string_id" : "string_id"}!(\n    /// Upstream brand \`${brand}\`.\n    ${name}\n);`);
  } else {
    brandCode.push(`scalar_id!(\n    /// Upstream brand \`${brand}\`.\n    ${name}, ${numberType(ast)}\n);`);
  }
  return name;
};

const numberType = (ast) => {
  const checks = (ast.checks ?? []).flatMap((c) => (c._tag === "FilterGroup" ? c.checks : [c]));
  const ids = checks.map((c) => c.annotations?.representation);
  const isInt = ids.some((r) => r?.id === "effect/schema/isInt");
  if (!isInt) return "f64";
  const nonNegative = ids.some(
    (r) =>
      (r?.id === "effect/schema/isGreaterThanOrEqualTo" && Number(r.payload?.minimum ?? r.payload) >= 0) ||
      (r?.id === "effect/schema/isGreaterThan" && Number(r.payload?.exclusiveMinimum ?? r.payload) >= 0) ||
      (r?.id === "effect/schema/isBetween" && Number(r.payload?.minimum) >= 0),
  );
  return nonNegative ? "u64" : "i64";
};

// ---------------------------------------------------------------------------
// Type resolution
// ---------------------------------------------------------------------------
const inProgress = new Map();

const isUnknownUnionMember = (ast) =>
  ast._tag === "Declaration" &&
  !ast.annotations?.identifier &&
  !representationId(ast) &&
  !ast.annotations?.toCodecJson &&
  (!ast.encoding || lastEncoding(ast)._tag === "Objects");

/** Flattens nested unions; returns { members, hasNull, hasUndefined, open }. */
const flattenUnion = (ast, acc = { members: [], hasNull: false, hasUndefined: false, open: false }, depth = 0) => {
  for (const member of ast.types) {
    const enc = lastEncoding(member);
    const useType = !enc || enc._tag === "Unknown";
    if (member._tag === "Null") acc.hasNull = true;
    else if (member._tag === "Undefined" || member._tag === "Void") acc.hasUndefined = true;
    else if (isUnknownUnionMember(member)) acc.open = true;
    else if (member._tag === "Union" && useType && !brandOf(member) && depth < 8) {
      flattenUnion(member, acc, depth + 1);
    } else acc.members.push(member);
  }
  return acc;
};

const literalValues = (ast) => {
  const node = wireNode(ast);
  if (node._tag === "Literal") return [node.literal];
  if (node._tag === "Union" && node.types.length > 0 && node.types.every((t) => t._tag === "Literal")) {
    return node.types.map((t) => t.literal);
  }
  return undefined;
};

const objectsOf = (ast) => {
  const node = wireNode(ast);
  return node._tag === "Objects" ? node : undefined;
};

const findDiscriminant = (members) => {
  const objects = members.map(objectsOf);
  if (objects.some((o) => !o) || objects.length < 2) return undefined;
  for (const candidate of objects[0].propertySignatures) {
    if (typeof candidate.name !== "string") continue;
    const seen = new Set();
    let ok = true;
    const tags = [];
    for (const object of objects) {
      const prop = object.propertySignatures.find((p) => p.name === candidate.name);
      const values = prop && !prop.type.context?.isOptional ? literalValues(prop.type) : undefined;
      if (!values || values.some((v) => typeof v !== "string" || seen.has(v))) {
        ok = false;
        break;
      }
      values.forEach((v) => seen.add(v));
      tags.push(values);
    }
    if (ok) return { field: candidate.name, tags };
  }
  return undefined;
};

const variantNameForType = (rs) => {
  if (rs === "String") return "Text";
  if (rs === "bool") return "Bool";
  if (rs === "f64" || rs === "i64" || rs === "u64") return "Number";
  if (rs === "Json") return "Json";
  let m = rs.match(/^Vec<(.+)>$/);
  if (m) return `${variantNameForType(m[1])}List`;
  m = rs.match(/^Box<(.+)>$/);
  if (m) return variantNameForType(m[1]);
  m = rs.match(/^BTreeMap<.+, (.+)>$/);
  if (m) return `${variantNameForType(m[1])}Map`;
  return variant(rs) || "Value";
};

const dedupe = (names) => {
  const count = new Map();
  return names.map((n) => {
    const c = (count.get(n) ?? 0) + 1;
    count.set(n, c);
    return c === 1 ? n : `${n}${c}`;
  });
};

const defineUnion = (ast, hint) => {
  const key = identityKey(ast);
  if (named.has(key) && moduleOf.has(named.get(key))) return named.get(key);
  if (inProgress.has(key)) return inProgress.get(key);
  const flat = flattenUnion(ast);
  const members = flat.members;
  const preNamed = named.get(key);

  // Pure string literal unions.
  const allLiteral = members.length > 0 && members.every((m) => m._tag === "Literal");
  if (allLiteral && members.every((m) => typeof m.literal === "string")) {
    if (members.length === 1 && !preNamed) return literalType(members[0].literal);
    const name = preNamed ?? uniqueName(hint);
    named.set(key, name);
    const variants = dedupe(members.map((m, i) => variant(m.literal) || (m.literal === "" ? "Empty" : `Variant${i}`)));
    const body = members.map((m, i) => `        ${variants[i]} = ${rustStr(m.literal)},`).join("\n");
    emit(name, `string_enum!(\n${describe(ast, "    ")}    ${name} {\n${body}\n    }\n);`);
    return name;
  }
  if (allLiteral && members.every((m) => typeof m.literal === "boolean")) return "bool";
  if (allLiteral && members.every((m) => typeof m.literal === "number")) {
    return members.every((m) => Number.isInteger(m.literal)) ? "i64" : "f64";
  }
  const stringish = (m) => m._tag === "String" || m._tag === "TemplateLiteral" || (m._tag === "Literal" && typeof m.literal === "string");
  if (members.length > 0 && members.every((m) => stringish(m) && !brandOf(m))) return "String";
  if (members.length === 0) return flat.hasNull || flat.hasUndefined ? "Void" : "Never";
  if (members.length === 1 && !flat.open && !preNamed) return resolve(members[0], hint);

  const name = preNamed ?? uniqueName(hint);
  named.set(key, name);
  inProgress.set(key, name);
  const savedModule = currentModule;
  const discriminant = findDiscriminant(members);
  let code;
  if (discriminant) {
    const variantNames = dedupe(discriminant.tags.map((tags, i) => variant(tags[0]) || `Variant${i}`));
    const rows = members.map((member, i) => {
      const ty = resolve(member, `${name}${variantNames[i]}`);
      return `        ${variantNames[i]}(${ty}) = [${discriminant.tags[i].map(rustStr).join(", ")}],`;
    });
    currentModule = savedModule;
    code = `tagged_union!(\n${describe(ast, "    ")}    ${flat.open ? "open" : "closed"} ${name}, ${rustStr(discriminant.field)}, {\n${rows.join("\n")}\n    }\n);`;
  } else {
    if (flat.open) warn(`open union ${name} has no discriminant; emitted untagged`);
    const types = members.map((member, i) => resolve(member, `${name}Variant${i + 1}`));
    const uniqueTypes = [...new Set(types)];
    const variantNames = dedupe(uniqueTypes.map(variantNameForType));
    const rows = uniqueTypes.map((ty, i) => `    ${variantNames[i]}(${ty}),`);
    if (flat.open) rows.push("    /// A member this build does not know about.\n    Unknown(Json),");
    currentModule = savedModule;
    code = `${describe(ast)}#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]\n#[serde(untagged)]\n#[allow(clippy::large_enum_variant)]\npub enum ${name} {\n${rows.join("\n")}\n}`;
  }
  inProgress.delete(key);
  emit(name, code);
  return name;
};

const describe = (ast, indent = "") => {
  const text = ast.annotations?.description ?? ast.annotations?.title;
  return typeof text === "string" && text.trim() !== "" ? `${docLines(text.trim(), indent)}\n` : "";
};

const fieldInfo = (ast, hint) => {
  let node = ast;
  const enc = lastEncoding(node);
  let optional = Boolean(node.context?.isOptional || enc?.context?.isOptional);
  let lenient = false;
  let nullable = false;
  if (enc) {
    if (enc._tag === "Unknown") {
      lenient = true; // ForwardCompatibleOptional / ForwardCompatibleNullable / OmittedWhenNull
      if (!enc.context?.isOptional && node.context?.isOptional === undefined) optional = false;
    }
  }
  let lenientVec = false;
  let inner;
  const forwardArray = forwardCompatibleArrayElement(node);
  if (forwardArray) {
    lenientVec = true;
    inner = `Vec<${resolve(forwardArray, `${hint}Item`)}>`;
  } else if (node._tag === "Union" && (!enc || enc._tag === "Unknown")) {
    const flat = flattenUnion(node);
    if (flat.hasUndefined) optional = true;
    if (flat.hasNull) nullable = true;
    if (flat.hasNull || flat.hasUndefined) {
      if (flat.members.length === 1 && !flat.open) {
        const only = flat.members[0];
        const onlyArray = forwardCompatibleArrayElement(only);
        if (onlyArray) {
          lenientVec = true;
          inner = `Vec<${resolve(onlyArray, `${hint}Item`)}>`;
        } else inner = resolve(only, hint);
      } else if (flat.members.length === 0) inner = "Void";
      else inner = resolveUnionWithoutNullish(node, hint);
    } else inner = resolve(node, hint);
  } else {
    inner = resolve(node, hint);
  }
  return { optional, nullable, lenient, lenientVec, inner };
};

/** Detects `ForwardCompatibleArray(element)` and returns the element type node. */
const forwardCompatibleArrayElement = (ast) => {
  if (ast._tag !== "Arrays" || !ast.encoding) return undefined;
  const enc = lastEncoding(ast);
  if (enc._tag !== "Arrays" || enc.rest.length !== 1 || ast.rest.length !== 1) return undefined;
  const encEl = enc.rest[0];
  if (encEl._tag !== "Union") return undefined;
  const unknownEl = encEl.types.find((t) => t._tag === "Undefined" && t.encoding && lastEncoding(t)._tag === "Unknown");
  if (!unknownEl) return undefined;
  return encEl.types.find((t) => t !== unknownEl);
};

const resolveUnionWithoutNullish = (ast, hint) => {
  // The named union (if exported) keeps its name; null/undefined live on the field.
  return defineUnion(ast, hint);
};

const defineStruct = (ast, hint) => {
  const key = identityKey(ast);
  if (named.has(key) && moduleOf.has(named.get(key))) return named.get(key);
  if (inProgress.has(key)) return inProgress.get(key);
  const name = named.get(key) ?? uniqueName(hint);
  named.set(key, name);
  inProgress.set(key, name);
  const savedModule = currentModule;
  const fieldNames = dedupe(ast.propertySignatures.map((p) => snake(String(p.name))));
  let allOptional = true;
  const rows = ast.propertySignatures.map((prop, i) => {
    const wireName = String(prop.name);
    const rustName = fieldNames[i];
    const info = fieldInfo(prop.type, `${name}${pascal(wireName)}`);
    const attrs = [];
    const bare = rustName.replace(/^r#/, "");
    if (bare !== wireName) attrs.push(`rename = ${rustStr(wireName)}`);
    let ty = info.inner;
    if (info.optional && info.nullable && !info.lenient && !info.lenientVec) {
      ty = `Option<Option<${ty}>>`;
      attrs.push("default", `with = "double_option"`, `skip_serializing_if = "Option::is_none"`);
    } else if (info.optional) {
      ty = `Option<${ty}>`;
      attrs.push("default", `skip_serializing_if = "Option::is_none"`);
      if (info.lenientVec) attrs.push(`deserialize_with = "lenient_option_vec"`);
      else if (info.lenient) attrs.push(`deserialize_with = "lenient_option"`);
    } else if (info.nullable) {
      ty = `Option<${ty}>`;
      attrs.push("default");
      if (info.lenientVec) attrs.push(`deserialize_with = "lenient_option_vec"`);
      else if (info.lenient) attrs.push(`deserialize_with = "lenient_option"`);
    } else {
      if (info.lenientVec) attrs.push(`deserialize_with = "lenient_vec"`);
      allOptional = false;
    }
    const doc = describe(prop.type, "    ");
    const attr = attrs.length > 0 ? `    #[serde(${attrs.join(", ")})]\n` : "";
    return `${doc}${attr}    pub ${rustName}: ${ty},`;
  });
  if (ast.indexSignatures.length > 0) {
    const value = ast.indexSignatures.length === 1 ? resolve(ast.indexSignatures[0].type, `${name}Extra`) : "Json";
    rows.push(`    /// Additional keys allowed by the upstream index signature.\n    #[serde(flatten)]\n    pub extra: BTreeMap<String, ${value}>,`);
  }
  currentModule = savedModule;
  inProgress.delete(key);
  const derives = ["Debug", "Clone", "PartialEq", "Serialize", "Deserialize"];
  if (allOptional) derives.splice(3, 0, "Default");
  const body = rows.length > 0 ? ` {\n${rows.join("\n")}\n}` : " {}";
  emit(name, `${describe(ast)}#[derive(${derives.join(", ")})]\npub struct ${name}${body}`);
  return name;
};

const resolve = (ast, hint) => {
  if (brandOf(ast) && (ast._tag === "String" || ast._tag === "Number")) return brandType(ast);
  const enc = lastEncoding(ast);
  switch (ast._tag) {
    case "String":
    case "TemplateLiteral":
      return "String";
    case "Number":
      return numberType(ast);
    case "BigInt":
      return "String";
    case "Boolean":
      return "bool";
    case "Null":
    case "Undefined":
    case "Void":
      return "Void";
    case "Never":
      return "Never";
    case "Unknown":
    case "Any":
    case "ObjectKeyword":
      return "Json";
    case "Literal":
      if (typeof ast.literal === "string") return literalType(ast.literal);
      if (typeof ast.literal === "boolean") return "bool";
      if (typeof ast.literal === "number") return Number.isInteger(ast.literal) ? "i64" : "f64";
      return "Json";
    case "Suspend": {
      const target = ast.thunk();
      return `Box<${resolve(target, hint)}>`;
    }
    case "Declaration": {
      const id = representationId(ast);
      if (ast.annotations?.identifier && enc) {
        const key = identityKey(ast);
        const target = wireNode(ast);
        const targetKey = identityKey(target);
        if (named.has(key) && !named.has(targetKey)) named.set(targetKey, named.get(key));
        if (!named.has(targetKey)) named.set(targetKey, uniqueName(pascal(ast.annotations.identifier)));
        return resolve(target, hint);
      }
      if (id === "effect/schema/DateTimeUtc") return "DateTimeUtc";
      if (id === "effect/schema/Json") return "Json";
      if (id === "effect/schema/Redacted") return resolve(ast.typeParameters[0], hint);
      // `OptionFromNullOr` and friends carry their own wire encoding; a bare `Option` uses the tagged codec form.
      if (id === "effect/schema/Option" && enc && enc._tag !== "Unknown") return resolveNullable(enc, hint);
      if (id === "effect/schema/Option") return `EffectOption<${resolve(ast.typeParameters[0], hint)}>`;
      if (id === "effect/schema/Duration" && enc?._tag === "Number") return "DurationMillis";
      if (id === "effect/schema/Uint8Array") return "Json";
      if (enc && enc._tag !== "Unknown") return resolve(enc, hint);
      warn(`unhandled declaration at ${hint}: ${id ?? JSON.stringify(Object.keys(ast.annotations ?? {}))}`);
      return "Json";
    }
    case "Arrays": {
      const forwardArray = forwardCompatibleArrayElement(ast);
      if (forwardArray) return `Vec<${resolve(forwardArray, `${hint}Item`)}>`;
      if (enc && enc._tag !== "Unknown") return resolve(enc, hint);
      if (ast.elements.length === 0 && ast.rest.length === 1) return `Vec<${resolveNullable(ast.rest[0], `${hint}Item`)}>`;
      if (ast.rest.length === 0 && ast.elements.length > 0 && ast.elements.every((e) => !e.context?.isOptional)) {
        const parts = ast.elements.map((e, i) => resolveNullable(e, `${hint}Item${i + 1}`));
        return parts.length === 1 ? `(${parts[0]},)` : `(${parts.join(", ")})`;
      }
      if (ast.elements.length > 0 && ast.rest.length === 1) {
        const all = [...ast.elements, ast.rest[0]].map((e, i) => resolveNullable(e, `${hint}Item${i + 1}`));
        if (new Set(all).size === 1) return `Vec<${all[0]}>`;
      }
      warn(`complex tuple at ${hint}; emitted Vec<Json>`);
      return "Vec<Json>";
    }
    case "Objects": {
      if (enc && enc._tag !== "Unknown") return resolve(enc, hint);
      if (ast.propertySignatures.length === 0) {
        if (ast.indexSignatures.length === 1) {
          const sig = ast.indexSignatures[0];
          const keyTy = brandOf(sig.parameter) && sig.parameter._tag === "String" ? brandType(sig.parameter) : keyType(sig.parameter, hint);
          return `BTreeMap<${keyTy}, ${resolveNullable(sig.type, `${hint}Value`)}>`;
        }
        if (ast.indexSignatures.length === 0) {
          const key = identityKey(ast);
          if (!named.has(key)) return "BTreeMap<String, Json>";
        } else return "BTreeMap<String, Json>";
      }
      return defineStruct(ast, hint);
    }
    case "Union": {
      if (enc && enc._tag !== "Unknown") return resolve(enc, hint);
      const flat = flattenUnion(ast);
      if (flat.hasNull || flat.hasUndefined) return resolveNullable(ast, hint);
      return defineUnion(ast, hint);
    }
    default:
      warn(`unhandled AST tag ${ast._tag} at ${hint}`);
      return "Json";
  }
};

const keyType = (ast, hint) => {
  const literals = literalValues(ast);
  if (literals && literals.every((l) => typeof l === "string") && ast._tag === "Union") {
    const key = identityKey(ast);
    return named.has(key) ? defineUnion(ast, hint) : "String";
  }
  return "String";
};

/** Value position where null/undefined must fold into `Option`. */
const resolveNullable = (ast, hint) => {
  const enc = lastEncoding(ast);
  if (ast._tag === "Union" && (!enc || enc._tag === "Unknown")) {
    const flat = flattenUnion(ast);
    if (flat.hasNull || flat.hasUndefined) {
      if (flat.members.length === 0) return "Void";
      const inner = flat.members.length === 1 && !flat.open ? resolve(flat.members[0], hint) : defineUnion(ast, hint);
      return `Option<${inner}>`;
    }
  }
  return resolve(ast, hint);
};

// ---------------------------------------------------------------------------
// Pass 1: assign names to every exported schema
// ---------------------------------------------------------------------------
const modules = [];
for (const file of files) {
  const mod = await load(`${file}.ts`);
  modules.push({ file, mod, module: snake(file).replace(/^r#/, "") });
}
const exportedSchemas = [];
const seenExports = new Set();
for (const { file, mod, module } of modules) {
  for (const [exportName, value] of Object.entries(mod)) {
    if (seenExports.has(exportName)) continue;
    if (!Schema.isSchema(value)) continue;
    seenExports.add(exportName);
    exportedSchemas.push({ file, module, exportName, ast: value.ast });
  }
}
const aliasOf = new Map();
for (const entry of exportedSchemas) {
  const { exportName, ast } = entry;
  if (brandOf(ast) && (ast._tag === "String" || ast._tag === "Number")) continue;
  const target = wireNode(ast);
  const keys = [identityKey(ast), identityKey(target)].filter((k) => k !== undefined);
  if (keys.length === 0) continue;
  const existing = keys.map((k) => named.get(k)).find(Boolean);
  if (existing) {
    aliasOf.set(exportName, existing);
    continue;
  }
  const name = uniqueName(pascal(exportName));
  entry.rustName = name;
  for (const key of keys) named.set(key, name);
}

// ---------------------------------------------------------------------------
// Pass 2: emit definitions module by module
// ---------------------------------------------------------------------------
const aliasCode = new Map();
const pushAlias = (module, code) => {
  if (!aliasCode.has(module)) aliasCode.set(module, []);
  aliasCode.get(module).push(code);
};
for (const entry of exportedSchemas) {
  currentModule = entry.module;
  const { exportName, ast } = entry;
  let rs;
  try {
    rs = resolveNullable(ast, pascal(exportName));
  } catch (error) {
    warn(`failed to generate ${exportName}: ${error.stack}`);
    continue;
  }
  entry.resolved = rs;
  const wanted = pascal(exportName);
  if (rs !== wanted && !usedNames.has(wanted)) {
    usedNames.add(wanted);
    pushAlias(entry.module, `/// Upstream \`${exportName}\`.\npub type ${wanted} = ${rs};`);
  } else if (rs !== wanted && aliasOf.has(exportName) && !moduleOf.has(wanted) && !brandTypes.has(wanted)) {
    // name collision with something unrelated; skip silently
  }
}

// ---------------------------------------------------------------------------
// RPC inventory
// ---------------------------------------------------------------------------
const rpcModule = modules.find((m) => m.file === "rpc").mod;
const rpcRows = [];
currentModule = "rpc";
const groups = Object.entries(rpcModule).filter(([, v]) => v && v.requests instanceof Map);
const seenRpc = new Set();
for (const [, group] of groups) {
  for (const rpc of group.requests.values()) {
    if (seenRpc.has(rpc._tag)) continue;
    seenRpc.add(rpc._tag);
    const base = pascal(rpc._tag);
    const isStream = "success" in rpc.successSchema && "error" in rpc.successSchema && rpc.successSchema.ast._tag === "Declaration";
    const successAst = isStream ? rpc.successSchema.success.ast : rpc.successSchema.ast;
    const errorAst = isStream ? rpc.successSchema.error.ast : rpc.errorSchema.ast;
    rpcRows.push({
      method: rpc._tag,
      base,
      stream: isStream,
      payload: resolveNullable(rpc.payloadSchema.ast, `${base}RpcPayload`),
      success: resolveNullable(successAst, `${base}RpcSuccess`),
      error: resolveNullable(errorAst, `${base}RpcError`),
    });
  }
}

const methodConstants = [];
for (const [exportName, value] of Object.entries(rpcModule)) {
  if (value && typeof value === "object" && !Schema.isSchema(value) && !(value.requests instanceof Map)) {
    const entries = Object.entries(value);
    if (entries.length > 0 && entries.every(([, v]) => typeof v === "string")) {
      methodConstants.push({ exportName, entries });
    }
  }
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------
const constCode = new Map();
const seenConst = new Set();
const isPlainJson = (value, depth = 0) => {
  if (depth > 12) return false;
  if (value === null) return true;
  switch (typeof value) {
    case "string":
    case "boolean":
      return true;
    case "number":
      return Number.isFinite(value);
    case "object": {
      if (Array.isArray(value)) return value.every((v) => isPlainJson(v, depth + 1));
      const proto = Object.getPrototypeOf(value);
      if (proto !== Object.prototype && proto !== null) return false;
      return Object.values(value).every((v) => v === undefined || isPlainJson(v, depth + 1));
    }
    default:
      return false;
  }
};
const rawString = (text) => {
  let hashes = "#";
  while (text.includes(`"${hashes}`)) hashes += "#";
  return `r${hashes}"${text}"${hashes}`;
};
for (const { mod, module } of modules) {
  for (const [exportName, value] of Object.entries(mod)) {
    if (seenConst.has(exportName) || Schema.isSchema(value)) continue;
    const constName = /^[A-Z0-9_]+$/.test(exportName) ? exportName : words(exportName).join("_").toUpperCase();
    let code;
    if (typeof value === "string") code = `pub const ${constName}: &str = ${rawString(value)};`;
    else if (typeof value === "boolean") code = `pub const ${constName}: bool = ${value};`;
    else if (typeof value === "number" && Number.isFinite(value)) {
      code = Number.isInteger(value) ? `pub const ${constName}: i64 = ${value};` : `pub const ${constName}: f64 = ${value};`;
    } else if (typeof value === "object" && value !== null && isPlainJson(value)) {
      code = `/// JSON encoding of the upstream constant.\npub const ${constName}_JSON: &str = ${rawString(JSON.stringify(value))};`;
    } else continue;
    seenConst.add(exportName);
    if (!constCode.has(module)) constCode.set(module, []);
    constCode.get(module).push(`/// Upstream \`${exportName}\`.\n${code}`);
  }
}

// ---------------------------------------------------------------------------
// Write files
// ---------------------------------------------------------------------------
const HEADER = "// @generated by tools/gen-contracts.mjs from the upstream contracts package. Do not edit by hand.\n";
const PRELUDE = "#![allow(clippy::large_enum_variant, clippy::module_inception)]\n\n#[allow(unused_imports)]\nuse super::*;\n";
fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(outDir, { recursive: true });
const written = [];
const writeModule = (module, blocks) => {
  fs.writeFileSync(path.join(outDir, `${module}.rs`), `${HEADER}${PRELUDE}\n${blocks.join("\n\n")}\n`);
  written.push(module);
};
const allModules = new Set([...moduleCode.keys(), ...constCode.keys(), ...aliasCode.keys()]);
allModules.delete("rpc");
for (const module of [...allModules].sort()) {
  writeModule(module, [...(constCode.get(module) ?? []), ...(moduleCode.get(module) ?? []), ...(aliasCode.get(module) ?? [])]);
}
writeModule("brands", brandCode);
writeModule("literals", literalCode);

// rpc module
{
  // Marker structs share names with payload types, so type positions are qualified.
  const qual = (ty) => ty.replace(/\b[A-Z][A-Za-z0-9_]*\b/g, (id) => (/^(Option|Vec|String|Box)$/.test(id) ? id : `super::${id}`));
  const blocks = [...(constCode.get("rpc") ?? []), ...(moduleCode.get("rpc") ?? []), ...(aliasCode.get("rpc") ?? [])];
  const variants = dedupe(rpcRows.map((r) => r.base));
  blocks.push(
    `string_enum!(\n    /// Every websocket RPC method exposed by the upstream \`WsRpcGroup\`.\n    WsRpcMethod {\n${rpcRows
      .map((r, i) => `        ${variants[i]} = ${rustStr(r.method)},`)
      .join("\n")}\n    }\n);`,
  );
  for (const { exportName, entries } of methodConstants) {
    const modName = snake(exportName).replace(/^r#/, "");
    blocks.push(
      `/// Upstream \`${exportName}\`: method names keyed by their upstream identifier.\npub mod ${modName} {\n${entries
        .map(([k, v]) => `    pub const ${words(k).join("_").toUpperCase()}: &str = ${rustStr(v)};`)
        .join("\n")}\n}`,
    );
  }
  blocks.push(
    `/// Typed description of one websocket RPC.\npub trait RpcDefinition {\n    /// Wire method name (the request \`tag\`).\n    const METHOD: &'static str;\n    /// Whether the success channel is a stream of \`Success\` chunks.\n    const STREAM: bool;\n    type Payload: Serialize + serde::de::DeserializeOwned;\n    type Success: Serialize + serde::de::DeserializeOwned;\n    type Error: Serialize + serde::de::DeserializeOwned;\n}`,
  );
  blocks.push(
    `/// Untyped inventory row for one websocket RPC.\n#[derive(Debug, Clone, Copy, PartialEq, Eq)]\npub struct RpcDescriptor {\n    pub method: &'static str,\n    pub stream: bool,\n    /// Rust type names of the payload, success and error schemas.\n    pub payload: &'static str,\n    pub success: &'static str,\n    pub error: &'static str,\n}`,
  );
  blocks.push(
    `/// Every websocket RPC in upstream declaration order.\npub const WS_RPCS: &[RpcDescriptor] = &[\n${rpcRows
      .map(
        (r) =>
          `    RpcDescriptor { method: ${rustStr(r.method)}, stream: ${r.stream}, payload: ${rustStr(r.payload)}, success: ${rustStr(r.success)}, error: ${rustStr(r.error)} },`,
      )
      .join("\n")}\n];`,
  );
  blocks.push(
    `/// One marker type per websocket RPC, implementing [\`RpcDefinition\`].\npub mod methods {\n    use super::RpcDefinition;\n\n${rpcRows
      .map(
        (r, i) =>
          `    /// \`${r.method}\`\n    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]\n    pub struct ${variants[i]};\n    impl RpcDefinition for ${variants[i]} {\n        const METHOD: &'static str = ${rustStr(r.method)};\n        const STREAM: bool = ${r.stream};\n        type Payload = ${qual(r.payload)};\n        type Success = ${qual(r.success)};\n        type Error = ${qual(r.error)};\n    }`,
      )
      .join("\n\n")}\n}`,
  );
  writeModule("rpc", blocks);
}

written.sort();
fs.writeFileSync(
  path.join(outDir, "mod.rs"),
  `${HEADER}//! Wire model generated from the upstream contracts package, one module per upstream file.\n\n#[allow(unused_imports)]\nuse crate::support::*;\n#[allow(unused_imports)]\nuse crate::{opaque_string_id, scalar_id, string_enum, string_id, string_literal, tagged_union};\n#[allow(unused_imports)]\nuse serde::{Deserialize, Serialize};\n#[allow(unused_imports)]\nuse std::collections::BTreeMap;\n\n${written
    .map((m) => `pub mod ${m};`)
    .join("\n")}\n\n${written
    .filter((m) => m !== "rpc")
    .map((m) => `pub use ${m}::*;`)
    .join("\n")}\npub use rpc::*;\n`,
);

// Optional verification aid: export name -> Rust type, for round-trip fixtures generated outside the repository.
if (process.env.T3RS_TYPE_MAP) {
  fs.writeFileSync(
    process.env.T3RS_TYPE_MAP,
    JSON.stringify(Object.fromEntries(exportedSchemas.filter((e) => e.resolved).map((e) => [e.exportName, e.resolved]))),
  );
}
for (const w of [...new Set(warnings)]) console.error(`warning: ${w}`);
console.error(`modules: ${written.length}, exported schemas: ${exportedSchemas.length}, rpcs: ${rpcRows.length}, literals: ${literalTypes.size}, brands: ${brandTypes.size}`);
