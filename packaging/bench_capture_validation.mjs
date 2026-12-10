// End-to-end protocol validation and frame classification for synthetic text.
// CF_WIRE_PROTOCOL selects a frozen baseline without changing fixture data.
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";
class LegacyBytes extends Uint8Array {static fromBase64=undefined;}
const context=vm.createContext({TextEncoder,TextDecoder,atob,btoa,
  ...(process.argv.includes("--legacy")?{Uint8Array:LegacyBytes}:{})});
vm.runInContext(readFileSync(process.env.CF_WIRE_PROTOCOL??new URL("chatgpt_capture/extension/protocol.js",import.meta.url),"utf8"),context);
const p=context.codexFreeCaptureProtocol;
const mode=process.argv[2]??"packed";
const conversation="10000000-0000-4000-a000-000000000001";
const text=mode==="packed"?"界🚀é".repeat(100000):
  mode==="ordinary"?"a".repeat(500000)+"🚀":
  mode==="large"?"a".repeat(600000)+"🚀":"short example";
const base={message_id:conversation+"-"+"a".repeat(64),role:"assistant"};
const message=mode==="packed"?{...base,text_b64:Buffer.from(text).toString("base64")}:{...base,text};
const request={conversation,messages:[message]};
const expected=Buffer.byteLength(text)>512*1024||Buffer.byteLength(JSON.stringify(request))>p.maxFrameBytes;
for(let i=0;i<(mode==="short"?100000:64);i++){
  assert.equal(p.validMessage(message),true);
  assert.equal(p.largeRequest(request,p.requestWireSize(request)),expected);
}
