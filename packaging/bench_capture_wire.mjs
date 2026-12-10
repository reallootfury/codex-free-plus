// Synthetic capture wire-sizing workload; run under CodSpeed walltime.
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";

const context=vm.createContext({TextEncoder,TextDecoder});
vm.runInContext(readFileSync(process.env.CF_WIRE_PROTOCOL??new URL("chatgpt_capture/extension/protocol.js",import.meta.url),"utf8"),context);
const p=context.codexFreeCaptureProtocol;
const mode=process.argv[2]??"sparse";
const text=mode==="dense"?"\\\"\n界😀".repeat(70000):
  mode==="short"?"A short captured message with a newline\n":
  ("a".repeat(8191)+"\n").repeat(96)+"escaped \" code 🚀";
const message={message_id:"0".repeat(101),role:"assistant",text};
const expected=Buffer.byteLength(JSON.stringify(message));
let total=0;
const count=mode==="short"?250000:128;
for(let i=0;i<count;i++)total+=p.messageWireSize(message);
assert.equal(total,expected*count);
