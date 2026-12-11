// Synthetic rendered-prose preflight. Use CodSpeed for timing; the fixture
// deliberately models DOM calls, not browser layout or innerText cost.
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";

const context=vm.createContext({TextEncoder,TextDecoder,NodeFilter:{SHOW_TEXT:4}});
const args=process.argv.slice(2);
vm.runInContext(readFileSync(args.find(arg=>arg!=="--scoped")??new URL("chatgpt_capture/extension/protocol.js",import.meta.url),"utf8"),context);
const protocol=context.codexFreeCaptureProtocol;
const id="10000000-0000-4000-a000-000000000001";
const text="Rendered\nmessage 🎮";
let walkers=0,renderedReads=0,visibilityChecks=0;
const leaf=()=>({nodeType:3,length:text.length,nextSibling:null});
function row(depth,branched){
  const first=leaf(),leaves=[first];
  if(branched){const other=leaf();first.nextSibling=other;leaves.push(other);}
  let firstChild=first;
  for(let i=0;i<depth;i++)firstChild={nodeType:1,firstChild,nextSibling:null};
  return {firstChild,matches:()=>true,closest:()=>null,checkVisibility(){visibilityChecks++;return true;},
    dataset:{messageAuthorRole:"user",messageId:id},querySelectorAll:()=>[],querySelector:()=>null,
    ownerDocument:{createTreeWalker(_scope,filter){assert.equal(filter,4);walkers++;
      let index=0;return {nextNode:()=>leaves[index++]??null};}},
    get innerText(){renderedReads++;return text;}};
}
const cases=[row(0,false),row(2,false),row(0,true),row(4,false)];
if(args.includes("--scoped")){
  for(let i=0;i<cases.length;i++){
    const prose=cases[i],wrapper=row(0,false);
    prose.closest=selector=>selector===protocol.messageSelector?wrapper:null;
    wrapper.querySelectorAll=()=>[prose];
    Object.defineProperty(wrapper,"innerText",{get(){assert.fail("scoped prose must not read the wrapper");}});
    cases[i]=wrapper;
  }
}
for(let round=0;round<60000;round++){
  for(const element of cases){
    const result=protocol.visibleMessage(element);
    assert.equal(result.text,text);
    assert.equal(result.id,id);
    assert.equal(result.element,element);
  }
}
assert.equal(renderedReads,240000);
console.log(JSON.stringify({renderedReads,walkers,visibilityChecks}));
