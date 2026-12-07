# Contract generator

`gen-contracts.mjs` regenerates `src/generated` from an upstream `pingdotgg/t3code` checkout. It needs Node.js 24 or newer (it imports the upstream `.ts` files directly).

1. Sparse-clone upstream at the reference commit with `packages/contracts` checked out.
2. Install the `effect` version from the upstream catalog so that `<upstream>/node_modules/effect` resolves.
3. Brands are erased from the schema AST at runtime. So that the generator can name them, change `brand` in `node_modules/effect/dist/Schema.js` to annotate the schema it receives:

   ```js
   export function brand(identifier) {
     return schema0 => { const schema = schema0.annotate({ t3rsBrand: identifier }); return make(schema.ast, { schema, identifier }); };
   }
   ```

4. From this crate, run:

   ```sh
   node tools/gen-contracts.mjs <upstream>/packages/contracts/src src/generated
   cargo fmt -p t3rs-contracts
   ```

The run ends with a count line; at `ede75ee` it reads `modules: 83, exported schemas: 1980, rpcs: 274, literals: 641, brands: 43`. A brand count of 1 means step 3 was skipped.

Setting `T3RS_TYPE_MAP=<file>` also writes a JSON map from upstream export name to Rust type, which is useful for round-trip checks against values encoded by upstream.
