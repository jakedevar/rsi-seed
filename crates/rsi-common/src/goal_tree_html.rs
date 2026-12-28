//! #9693: Pure Rust renderer producing one self-contained, offline,
//! iPad-friendly HTML page from a [`GoalTreeSnapshot`].

use crate::goal_tree::GoalTreeSnapshot;

/// Escape JSON for safe embedding inside `<script type="application/json">`.
/// Neutralizes `<`, `>`, `&`, and JS line separators so no content can break
/// out of `</script>`.
fn escape_json_for_script_tag(json: &str) -> String {
    let mut out = String::with_capacity(json.len() + 32);
    for ch in json.chars() {
        match ch {
            '<' => out.push_str(r"\u003c"),
            '>' => out.push_str(r"\u003e"),
            '&' => out.push_str(r"\u0026"),
            '\u{2028}' => out.push_str(r"\u2028"),
            '\u{2029}' => out.push_str(r"\u2029"),
            other => out.push(other),
        }
    }
    out
}

fn escape_html_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

const HEAD_BEFORE_TITLE: &str = r###"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>"###;

const HEAD_AFTER_TITLE: &str = r###"</title>
<style>
:root{
  --bg:#f5f3ee;--card:#fffdf9;--ink:#1c2420;--muted:#5f6a65;--rule:#d9d5ca;
  --passing:#1a644e;--failing:#a8433a;--not-run:#bf802e;--waiting:#4f6f9f;
  --confirmed:#1a644e;--guess:#bf802e;--blocked:#a8433a;--on:#fff;--on-guess:#1c2420;
}
@media (prefers-color-scheme:dark){
  :root{
    --bg:#131715;--card:#1b211e;--ink:#e9ece8;--muted:#9ba6a1;--rule:#2d3632;
    --passing:#49ad8b;--failing:#e07f74;--not-run:#e0a24c;--waiting:#8fa9d6;
    --confirmed:#49ad8b;--guess:#e0a24c;--blocked:#e07f74;--on:#101412;--on-guess:#101412;
  }
}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--ink);font:16px/1.5 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif}
main{max-width:1180px;margin:0 auto;padding:24px 18px 44px}
h1{font-size:26px;line-height:1.2;margin:0 0 2px;letter-spacing:-.01em}
h2{font-size:20px;line-height:1.25;margin:8px 0 6px}
h3{font-size:13px;margin:14px 0 2px;color:var(--muted);font-weight:600;text-transform:uppercase;letter-spacing:.04em}
p{margin:0 0 8px}
button{font:inherit;color:inherit}
.sub,.tally,.foot{color:var(--muted)}
.tally b{color:var(--ink);font-weight:600}
.foot{font-size:13px;margin-top:18px}
.card{background:var(--card);border:1px solid var(--rule);border-radius:12px;padding:14px 18px}
.ask{margin:14px 0}
.ask p{margin:0 0 6px}
.ask .dflt,.dflt{color:var(--muted)}
.bad{border-color:var(--failing);margin:14px 0}
.bad li{color:var(--failing)}
.chip{display:inline-block;padding:1px 9px;border-radius:999px;font-size:13px;font-weight:600;white-space:nowrap;
  border:2px solid var(--rule);color:var(--muted);background:var(--card)}
.chip.passing,.chip.confirmed{background:var(--passing);border-color:var(--passing);color:var(--on)}
.chip.failing,.chip.blocked{background:var(--failing);border-color:var(--failing);color:var(--on)}
.chip.not_run,.chip.guess{background:var(--not-run);border-color:var(--not-run);color:var(--on-guess)}
.chip.waiting{background:var(--waiting);border-color:var(--waiting);color:var(--on)}
.chip.you{border-color:var(--waiting);color:var(--ink)}
.chip.machine{border-color:var(--passing);color:var(--ink)}
.chip.issue{border-color:var(--ink);color:var(--ink)}
.id{font-weight:700;font-variant-numeric:tabular-nums}
.tabs{display:flex;gap:6px;margin:16px 0 10px;flex-wrap:wrap}
.tabs button{padding:6px 14px;min-height:40px;border-radius:999px;border:1px solid var(--rule);background:var(--card);cursor:pointer}
.tabs button[aria-selected="true"]{background:var(--ink);color:var(--bg);border-color:var(--ink)}
.cols{display:grid;grid-template-columns:minmax(0,1fr);gap:14px}
@media (min-width:920px){.cols.two{grid-template-columns:minmax(0,1.15fr) minmax(0,1fr);align-items:start}
  .cols.two aside{position:sticky;top:12px}}
.crumbs{display:flex;flex-wrap:wrap;gap:4px;align-items:center;margin:0 0 8px;color:var(--muted);font-size:14px}
.link{border:0;background:none;padding:2px 4px;cursor:pointer;text-decoration:underline;text-underline-offset:3px}
.tree,.tree ul{list-style:none;margin:0;padding:0}
.tree ul{margin-left:18px;border-left:2px solid var(--rule)}
.row{display:flex;align-items:stretch;gap:2px;margin:3px 0}
.tw{flex:0 0 34px;border:0;background:none;cursor:pointer;color:var(--muted);font-size:15px;border-radius:8px}
.tw:disabled{cursor:default;opacity:0}
.node{flex:1 1 auto;min-width:0;display:flex;align-items:center;gap:8px;flex-wrap:wrap;text-align:left;min-height:44px;
  padding:6px 10px;border-radius:10px;border:1px solid var(--rule);background:var(--card);cursor:pointer}
.node .t{flex:1 1 220px;min-width:0}
.node[aria-current="true"]{border-color:var(--ink);box-shadow:0 0 0 2px var(--ink)}
.node:focus-visible,.tw:focus-visible,.tabs button:focus-visible,.link:focus-visible,.jump:focus-visible{outline:3px solid var(--waiting);outline-offset:2px}
.tree .card{margin:4px 0 10px 36px}
.dot{flex:0 0 10px;width:10px;height:10px;border-radius:50%;background:var(--passing)}
.dot.passing,.dot.confirmed{background:var(--passing)}
.dot.failing,.dot.blocked{background:var(--failing)}
.dot.not_run,.dot.guess{background:var(--not-run)}
.dot.waiting{background:var(--waiting)}
.badges{display:flex;gap:4px;flex-wrap:wrap}
.checks,.needs{margin:4px 0 0;padding:0;list-style:none}
.checks li,.needs li{margin:0 0 8px;padding-left:12px;border-left:3px solid var(--rule)}
.checks li.passing{border-left-color:var(--passing)}
.checks li.failing{border-left-color:var(--failing)}
.checks li.not_run{border-left-color:var(--not-run)}
.checks li.waiting{border-left-color:var(--waiting)}
.checks code,.mono{font:13px ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;overflow-wrap:anywhere}
.out{margin:6px 0 0;padding:8px 10px;border-radius:8px;background:var(--bg);border:1px solid var(--rule);
  font:12px/1.4 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;white-space:pre-wrap;overflow-wrap:anywhere;max-height:220px;overflow:auto}
.jump{display:inline-flex;align-items:center;gap:6px;margin:2px 6px 4px 0;padding:4px 10px;min-height:36px;border-radius:999px;
  border:1px solid var(--rule);background:var(--bg);cursor:pointer}
.dec{margin:0 0 10px}
.dec[aria-current="true"]{border-color:var(--ink);box-shadow:0 0 0 2px var(--ink)}
.dec .head{display:flex;gap:8px;align-items:center;flex-wrap:wrap}
.dec .q{font-weight:600;flex:1 1 260px}
.quote{font-style:italic}
.src a{color:inherit}
.legend{display:flex;flex-wrap:wrap;gap:6px 16px;margin:10px 0 0;padding:0;list-style:none;color:var(--muted);font-size:14px}
.legend .dot{display:inline-block;margin-right:6px}
</style>
</head>
<body>
<main>
  <h1 id="title"></h1>
  <p class="sub" id="sub"></p>
  <p class="tally" id="tally"></p>
  <section class="card bad" id="problems" hidden></section>
  <section class="card bad" id="regressions" hidden></section>
  <section class="card ask" id="ask" hidden></section>
  <div class="tabs" id="tabs" role="tablist"></div>
  <div id="pane"></div>
  <p class="foot" id="foot"></p>
  <noscript>This page needs JavaScript enabled in a browser. It works offline.</noscript>
</main>

<script type="application/json" id="tree-data">"###;

const TAIL_AFTER_DATA: &str = r###"</script>

<script id="tree-lib">
"use strict";
const GT=(()=>{
  const kids=g=>g.children||[];
  const isLeaf=g=>kids(g).length===0;
  function walk(g,f,depth=0,parent=null){f(g,depth,parent);kids(g).forEach(c=>walk(c,f,depth+1,g));}
  function treeOf(snap){return snap&&snap.tree?snap.tree:snap;}
  function index(snap){
    const data=treeOf(snap),nodes=new Map(),parents=new Map();
    walk(data.goal,(g,d,p)=>{nodes.set(g.id,g);parents.set(g.id,p?p.id:null);});
    return{
      nodes,
      parents,
      decisions:new Map((data.decisions||[]).map(d=>[d.id,d])),
      sources:new Map((data.sources||[]).map(s=>[s.id,s])),
      derived:snap&&snap.nodes?snap.nodes:{}
    };
  }
  function leaves(g){const out=[];walk(g,n=>{if(isLeaf(n))out.push(n);});return out;}
  function dependsOn(g){const ids=[];walk(g,n=>(n.depends||[]).forEach(d=>{if(!ids.includes(d))ids.push(d);}));return ids;}
  function nodeStatus(g,ix){
    if(ix.derived&&ix.derived[g.id]&&ix.derived[g.id].status)return ix.derived[g.id].status;
    if(isLeaf(g)){
      const hasMachine=(g.checks||[]).some(c=>c.kind==="machine");
      return hasMachine?"not_run":"waiting";
    }
    const sts=leaves(g).map(l=>nodeStatus(l,ix));
    if(sts.includes("failing"))return"failing";
    if(sts.includes("not_run"))return"not_run";
    if(sts.includes("waiting"))return"waiting";
    return"passing";
  }
  function validate(snap){
    const data=treeOf(snap),p=[],ix=index(snap),seen=new Set();
    if(data.version!==1)p.push("version: expected 1");
    if(!data.project||!String(data.project).trim())p.push("project: project name missing");
    walk(data.goal,g=>{
      if(seen.has(g.id))p.push(g.id+": label used twice");
      seen.add(g.id);
      if(!g.intent||!String(g.intent).trim())p.push(g.id+": no intent");
      if(!g.holds||!String(g.holds).trim())p.push(g.id+": does not say what must stay true");
      if(isLeaf(g)&&!(g.checks||[]).length)p.push(g.id+": a leaf needs at least one check");
      (g.checks||[]).forEach(c=>{
        if(c.kind==="machine"){if(!c.name||!c.asserts||!c.run)p.push(g.id+": a machine check needs a name, what it asserts and run");}
        else if(c.kind==="human"){if(!c.question)p.push(g.id+": a sign-off needs its question");}
        else p.push(g.id+": unknown kind of check");
      });
      (g.depends||[]).forEach(d=>{if(!ix.decisions.has(d))p.push(g.id+": rests on a decision that is not listed, "+d);});
    });
    const ids=new Set();
    (data.decisions||[]).forEach(d=>{
      if(ids.has(d.id))p.push(d.id+": label used twice");
      ids.add(d.id);
      if(!["guess","confirmed","blocked"].includes(d.status))p.push(d.id+": status must be guess, confirmed or blocked");
      if(!(d.implied_by||[]).length)p.push(d.id+": none of your words imply it");
      if(!(d.needs||[]).length)p.push(d.id+": does not list the data it needs");
      (d.needs||[]).forEach(n=>{
        if(!n.what||!n.source||!["requested","granted","denied","public","yours"].includes(n.access))p.push(d.id+": a data need has what, source and access");
      });
      if(d.status!=="confirmed"&&!d.guess)p.push(d.id+": a guess must say what is guessed");
      if(!(d.changes||[]).length)p.push(d.id+": changes nothing in the tree");
      (d.changes||[]).forEach(id=>{if(!ix.nodes.has(id))p.push(d.id+": changes a node that is not in the tree, "+id);});
      (d.sources||[]).forEach(id=>{if(!ix.sources.has(id))p.push(d.id+": cites a source that is not listed, "+id);});
    });
    (data.questions||[]).forEach(q=>(q.decisions||[]).forEach(d=>{
      if(!ix.decisions.has(d))p.push(q.id+": asks about a decision that is not listed, "+d);
    }));
    return p;
  }
  function tally(snap){
    const data=treeOf(snap),ix=index(snap),ls=leaves(data.goal);
    const status={passing:0,failing:0,not_run:0,waiting:0};
    ls.forEach(l=>{const s=nodeStatus(l,ix);status[s]=(status[s]||0)+1;});
    const by={guess:0,confirmed:0,blocked:0};
    (data.decisions||[]).forEach(d=>{by[d.status]=(by[d.status]||0)+1;});
    return{leaves:ls.length,status,decisions:(data.decisions||[]).length,by};
  }
  return{kids,isLeaf,walk,treeOf,index,leaves,dependsOn,nodeStatus,validate,tally};
})();
if(typeof module!=="undefined")module.exports=GT;
</script>

<script>
"use strict";
(()=>{
  const snap=JSON.parse(document.getElementById("tree-data").textContent);
  const data=GT.treeOf(snap);
  const ix=GT.index(snap);
  const $=id=>document.getElementById(id);
  const el=(tag,cls,text)=>{const e=document.createElement(tag);if(cls)e.className=cls;if(text!=null)e.textContent=text;return e;};
  const statusWord={passing:"passing",failing:"failing",not_run:"not run",waiting:"waiting for you"};
  const decWord={guess:"guess",confirmed:"confirmed",blocked:"blocked"};
  const accessWord={requested:"asked for",granted:"granted",denied:"denied",public:"public",yours:"yours to say"};
  const state={tab:"tree",focus:data.goal.id,node:null,decision:null,open:new Set([data.goal.id]),moved:false};
  const narrow=window.matchMedia("(max-width:919px)");

  function chip(cls,text){return el("span","chip "+(cls||""),text);}
  function shortSha(s){return s?String(s).slice(0,10):"";}
  function path(id){const out=[];for(let at=id;at;at=ix.parents.get(at))out.unshift(at);return out;}
  function showNode(id){
    state.tab="tree";state.node=id;state.moved=true;
    const trail=path(id);
    if(!trail.includes(state.focus))state.focus=data.goal.id;
    trail.slice(0,-1).forEach(a=>state.open.add(a));
    render();
  }
  function showDecision(id){state.tab="decisions";state.decision=id;state.moved=true;render();}
  function jump(label,cls,onClick){
    const b=el("button","jump");b.type="button";
    b.append(el("span","id",label));
    if(cls)b.append(el("span","dot "+cls));
    b.addEventListener("click",onClick);
    return b;
  }

  function head(){
    const t=GT.tally(snap);
    $("title").textContent=data.project+": goal tree";
    const subParts=[];
    if(snap.commit)subParts.push("commit "+shortSha(snap.commit));
    if(snap.last_run&&snap.last_run.finished_at)subParts.push("last run "+snap.last_run.finished_at);
    if(data.as_of)subParts.push(data.as_of);
    $("sub").textContent=subParts.join(" · ");

    const tl=$("tally");tl.textContent="";
    const part=(n,text)=>{tl.append(el("b",null,String(n)),document.createTextNode(" "+text));};
    part(t.leaves,"leaves: ");
    part(t.status.passing,"passing · ");
    part(t.status.failing,"failing · ");
    part(t.status.not_run,"not run · ");
    part(t.status.waiting,"waiting for you");
    if(t.decisions){
      tl.append(document.createTextNode(" · "));
      part(t.decisions,"decisions ("+t.by.confirmed+" confirmed, "+t.by.guess+" guesses, "+t.by.blocked+" blocked)");
    }

    const bad=GT.validate(snap),box=$("problems");
    box.hidden=bad.length===0;box.textContent="";
    if(bad.length){
      box.append(el("h2",null,"This tree is not well formed"));
      const ul=el("ul");bad.forEach(b=>ul.append(el("li",null,b)));box.append(ul);
    }

    const regBox=$("regressions");
    const regEvents=(snap.events||[]).filter(e=>e.kind==="leaf_regressed");
    regBox.hidden=regEvents.length===0;regBox.textContent="";
    if(regEvents.length){
      regBox.append(el("h3",null,"Regressions (was passing, now failing)"));
      regEvents.slice(-5).reverse().forEach(ev=>{
        const p=el("p");
        p.append(jump(ev.leaf_id,"failing",()=>showNode(ev.leaf_id)));
        p.append(document.createTextNode(" "+ev.leaf_intent+" · "+shortSha(ev.previous_commit||"")+" → "+shortSha(ev.commit)+" · "+ev.occurred_at));
        regBox.append(p);
      });
    }

    const waitingLeaves=GT.leaves(data.goal).filter(l=>GT.nodeStatus(l,ix)==="waiting");
    const ask=$("ask");ask.textContent="";
    if(waitingLeaves.length||(data.questions||[]).length||data.say){
      ask.hidden=false;
      ask.append(el("h3",null,"With you"));
      waitingLeaves.forEach(l=>{
        const p=el("p");
        p.append(jump(l.id,"waiting",()=>showNode(l.id)));
        const qs=(l.checks||[]).filter(c=>c.kind==="human").map(c=>c.question).join(" ");
        p.append(document.createTextNode(" "+qs));
        ask.append(p);
      });
      (data.questions||[]).forEach(q=>{
        const p=el("p");
        p.append(el("span","id",q.id+" "),document.createTextNode(q.text+" "));
        p.append(el("span","dflt","If you say nothing: "+q.default));
        ask.append(p);
      });
      if(data.say)ask.append(el("p","dflt",data.say));
    }else{
      ask.hidden=true;
    }

    const footParts=["Done is derived from recorded check results at the current commit and operator answers."];
    if(data.record)footParts.unshift("Record: "+data.record+".");
    $("foot").textContent=footParts.join(" ");
  }

  function tabs(){
    const box=$("tabs");box.textContent="";
    const items=[["tree","Tree"],["decisions","Decisions ("+(data.decisions||[]).length+")"]];
    if((data.sources||[]).length)items.push(["sources","Sources ("+data.sources.length+")"]);
    items.forEach(([key,label])=>{
      const b=el("button",null,label);b.type="button";b.setAttribute("role","tab");
      b.setAttribute("aria-selected",String(state.tab===key));
      b.addEventListener("click",()=>{state.tab=key;render();});
      box.append(b);
    });
  }

  function treeRow(g){
    const li=el("li"),row=el("div","row"),leaf=GT.isLeaf(g),open=state.open.has(g.id);
    const derived=ix.derived[g.id]||null;
    const tw=el("button","tw",leaf?"":(open?"▾":"▸"));tw.type="button";tw.disabled=leaf;
    if(!leaf){
      tw.setAttribute("aria-label",(open?"Close ":"Open ")+g.id);
      tw.addEventListener("click",()=>{open?state.open.delete(g.id):state.open.add(g.id);render();});
    }
    const b=el("button","node");b.type="button";
    if(state.node===g.id)b.setAttribute("aria-current","true");
    const st=GT.nodeStatus(g,ix);
    const dot=el("span","dot "+st);dot.title=statusWord[st]||st;
    b.append(dot,el("span","id",g.id),el("span","t",g.intent));
    const badges=el("span","badges");
    badges.append(chip(st,statusWord[st]||st));
    if(leaf){
      const issueNum=g.issue||(derived&&derived.issue);
      if(issueNum)badges.append(chip("issue","#"+issueNum));
    }else if(derived&&derived.leaf_counts){
      const c=derived.leaf_counts;
      badges.append(chip("",c.passing+"/"+c.total+" passing"));
    }else{
      const n=GT.leaves(g).length;
      badges.append(chip("",n===1?"1 leaf":n+" leaves"));
    }
    b.append(badges);
    b.id="node-"+g.id;
    b.addEventListener("click",()=>{
      const again=state.node===g.id;
      state.node=again&&narrow.matches?null:g.id;
      if(!leaf&&!again)state.open.add(g.id);
      render();
    });
    row.append(tw,b);li.append(row);
    if(narrow.matches&&state.node===g.id)li.append(nodeCard(g));
    if(!leaf&&open){const ul=el("ul");GT.kids(g).forEach(c=>ul.append(treeRow(c)));li.append(ul);}
    return li;
  }

  function nodeCard(g){
    const card=el("section","card"),leaf=GT.isLeaf(g),st=GT.nodeStatus(g,ix);
    const derived=ix.derived[g.id]||null;
    const top=el("div","badges");
    top.append(chip("",g.id+" · "+(leaf?"leaf":"goal")),chip(st,statusWord[st]||st));
    if(derived&&derived.done)top.append(chip("passing","done"));
    const issueNum=g.issue||(derived&&derived.issue);
    if(issueNum)top.append(chip("issue","Issue #"+issueNum));
    card.append(top,el("h2",null,g.intent));
    card.append(el("h3",null,"What must stay true"),el("p",null,g.holds));

    if(derived&&derived.linked_issues&&derived.linked_issues.length){
      card.append(el("h3",null,"Linked Issues"));
      derived.linked_issues.forEach(iss=>{
        card.append(el("p",null,"#"+iss.display_number+" ["+iss.status+"] "+iss.title));
      });
    }

    const checks=(derived&&derived.checks&&derived.checks.length)?derived.checks:(g.checks||[]);
    if(checks.length){
      card.append(el("h3",null,"How we know"));
      const ul=el("ul","checks");
      checks.forEach(c=>{
        const cst=c.status||(c.kind==="machine"?"not_run":"waiting");
        const li=el("li",cst);
        if(c.kind==="machine"){
          li.append(chip(cst,statusWord[cst]||cst),document.createTextNode(" "),chip("machine","machine"),document.createTextNode(" "),el("code",null,c.name));
          li.append(el("p",null,c.asserts));
          if(c.run_summary)li.append(el("p","dflt mono",c.run_summary));
          if(c.result){
            const r=c.result;
            const meta=[
              r.passed?"passed":(r.timed_out?"timed out":"failed (exit "+(r.exit_code==null?"?":r.exit_code)+")"),
              "at "+shortSha(r.commit),
              r.ran_at
            ];
            if(c.stale)meta.push("older commit — re-run at "+shortSha(snap.commit));
            li.append(el("p","dflt",meta.join(" · ")));
            if(r.output_tail&&r.output_tail.trim()){
              const det=el("details");det.append(el("summary","dflt","Output"),el("pre","out",r.output_tail));
              li.append(det);
            }
          }else{
            li.append(el("p","dflt","Not yet run at "+shortSha(snap.commit)));
          }
        }else{
          li.append(chip(cst,statusWord[cst]||cst),document.createTextNode(" "),chip("you","you"));
          li.append(el("p",null,c.question));
          if(c.answer){
            const a=c.answer;
            li.append(el("p","quote","“"+a.answer+"”"));
            li.append(el("p","dflt",(a.approved?"Settled":"Rejected")+" by operator · "+a.answered_at));
          }else{
            li.append(el("p","dflt","Waiting for operator answer."));
          }
        }
        ul.append(li);
      });
      card.append(ul);
    }

    const deps=GT.dependsOn(g);
    if(deps.length){
      card.append(el("h3",null,"Rests on"));
      const box=el("div");
      deps.forEach(id=>{const d=ix.decisions.get(id);if(d)box.append(jump(id,d.status,()=>showDecision(id)));});
      card.append(box);
    }
    if(!leaf&&g.id!==state.focus){
      const z=el("button","link","Zoom in on "+g.id);z.type="button";
      z.addEventListener("click",()=>{state.focus=g.id;state.open.add(g.id);render();});
      card.append(z);
    }
    return card;
  }

  function treePane(){
    const wide=!narrow.matches,cols=el("div",wide?"cols two":"cols"),left=el("div");
    const goals=[];GT.walk(ix.nodes.get(state.focus),g=>{if(!GT.isLeaf(g))goals.push(g.id);});
    if(goals.length>1){
      const allOpen=goals.every(id=>state.open.has(id));
      const all=el("button","link",allOpen?"Close all":"Open all");all.type="button";
      all.addEventListener("click",()=>{state.open=new Set(allOpen?path(state.focus):path(state.focus).concat(goals));render();});
      left.append(all);
    }
    const trail=path(state.focus);
    if(trail.length>1){
      const crumbs=el("div","crumbs");
      trail.forEach((id,i)=>{
        if(i)crumbs.append(document.createTextNode("›"));
        const b=el("button","link",id+" "+ix.nodes.get(id).intent);b.type="button";
        b.addEventListener("click",()=>{state.focus=id;state.node=id;render();});
        crumbs.append(b);
      });
      left.append(crumbs);
    }
    const ul=el("ul","tree");ul.append(treeRow(ix.nodes.get(state.focus)));left.append(ul);
    const legend=el("ul","legend");
    ["passing","failing","not_run","waiting"].forEach(s=>{
      const li=el("li");li.append(el("span","dot "+s),document.createTextNode(statusWord[s]));legend.append(li);
    });
    left.append(legend);
    cols.append(left);
    if(wide){const right=el("aside");right.append(nodeCard(ix.nodes.get(state.node||state.focus)));cols.append(right);}
    return cols;
  }

  function line(card,label,text,cls){if(!text)return;card.append(el("h3",null,label),el("p",cls||null,text));}
  function decisionCard(d){
    const card=el("section","card dec");card.id="dec-"+d.id;
    if(state.decision===d.id)card.setAttribute("aria-current","true");
    const head=el("div","head");
    head.append(chip("",d.id),el("span","q",d.question),chip(d.status,decWord[d.status]||d.status));
    card.append(head);
    line(card,"Your words",(d.implied_by||[]).map(q=>"“"+q.replace(/^"|"$/g,"")+"”").join("  "),"quote");
    card.append(el("h3",null,"The data that settles it"));
    const ul=el("ul","needs");
    (d.needs||[]).forEach(n=>{
      const li=el("li");
      li.append(document.createTextNode(n.what+". "),el("span","dflt","Where: "+n.source+". Access: "+(accessWord[n.access]||n.access)+"."));
      ul.append(li);
    });
    card.append(ul);
    line(card,d.status==="confirmed"?"Decided":"My guess",d.guess);
    line(card,"Otherwise",d.otherwise);
    if(d.looked_up){
      const cites=(d.sources||[]).length?" ("+d.sources.join(", ")+")":"";
      line(card,"Looked up",d.looked_up+cites);
    }
    card.append(el("h3",null,"Changes"));
    const box=el("div");
    (d.changes||[]).forEach(id=>{const n=ix.nodes.get(id);if(n)box.append(jump(id,GT.nodeStatus(n,ix),()=>showNode(id)));});
    card.append(box);
    return card;
  }
  function decisionsPane(){
    const box=el("div");
    if(!(data.decisions||[]).length){
      box.append(el("section","card","No decisions recorded in this tree."));
      return box;
    }
    data.decisions.forEach(d=>box.append(decisionCard(d)));
    return box;
  }
  function sourcesPane(){
    const card=el("section","card src");
    (data.sources||[]).forEach(s=>{
      const p=el("p");
      p.append(el("span","id",s.id+" "));
      if(s.url){const a=el("a",null,s.title);a.href=s.url;a.rel="noopener";p.append(a);}
      else p.append(document.createTextNode(s.title));
      if(s.read)p.append(el("span","dflt"," · read "+s.read));
      card.append(p);
    });
    return card;
  }

  function render(){
    head();tabs();
    const pane=$("pane");pane.textContent="";
    pane.append(state.tab==="tree"?treePane():state.tab==="decisions"?decisionsPane():sourcesPane());
    if(state.moved){
      state.moved=false;
      const to=state.tab==="decisions"?$("dec-"+state.decision):state.tab==="tree"&&narrow.matches?$("node-"+state.node):null;
      if(to&&to.scrollIntoView)to.scrollIntoView({block:"center"});
    }
  }
  narrow.addEventListener("change",render);
  const at=decodeURIComponent((location.hash||"").slice(1));
  if(ix.nodes.has(at))showNode(at);
  else if(ix.decisions.has(at))showDecision(at);
  else{if(at==="decisions"||at==="sources")state.tab=at;render();}
})();
</script>
</body>
</html>
"###;

/// Render one self-contained, offline, iPad-friendly HTML page for `snapshot`.
#[must_use]
pub fn render_goal_tree_html(snapshot: &GoalTreeSnapshot) -> String {
    let title = format!("{}: goal tree", escape_html_text(&snapshot.tree.project));
    let raw_json = serde_json::to_string_pretty(snapshot)
        .unwrap_or_else(|_| "{}".to_string());
    let safe_json = escape_json_for_script_tag(&raw_json);

    let mut html = String::with_capacity(
        HEAD_BEFORE_TITLE.len()
            + title.len()
            + HEAD_AFTER_TITLE.len()
            + safe_json.len()
            + TAIL_AFTER_DATA.len()
            + 4,
    );
    html.push_str(HEAD_BEFORE_TITLE);
    html.push_str(&title);
    html.push_str(HEAD_AFTER_TITLE);
    html.push('\n');
    html.push_str(&safe_json);
    html.push('\n');
    html.push_str(TAIL_AFTER_DATA);
    html
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goal_tree::{
        GoalTreeStoredState, HumanCheckAnswer, derive_snapshot, parse_and_validate_goal_tree,
    };
    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn renders_self_contained_page_and_escapes_script_tags() {
        let raw = json!({
            "version": 1,
            "project": "Lantern <v1>",
            "goal": {
                "id": "G0",
                "intent": "Ship Lantern",
                "holds": "Everything holds.",
                "children": [
                    {
                        "id": "L1.1",
                        "intent": "Ask user",
                        "holds": "User approves.",
                        "checks": [{ "kind": "human", "question": "Good?" }]
                    }
                ]
            },
            "decisions": []
        })
        .to_string();
        let tree = parse_and_validate_goal_tree(&raw).unwrap();
        let pid = Uuid::new_v4();
        let mut stored = GoalTreeStoredState::empty(pid);
        let hostile = "Yes </script><script>alert(1)</script>";
        stored
            .leaves
            .entry("L1.1".into())
            .or_default()
            .human_answers
            .insert(
                "Good?".into(),
                HumanCheckAnswer {
                    question: "Good?".into(),
                    approved: true,
                    answer: hostile.into(),
                    answered_at: Utc::now(),
                    commit: Some("abc123".into()),
                },
            );
        let snap = derive_snapshot(pid, "Lantern".into(), tree, &stored, "abc123".into(), &[]);
        let html = render_goal_tree_html(&snap);
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("<title>Lantern &lt;v1&gt;: goal tree</title>"));
        assert!(!html.contains("<script>alert(1)"));
        let start = html
            .find(r#"<script type="application/json" id="tree-data">"#)
            .unwrap()
            + r#"<script type="application/json" id="tree-data">"#.len();
        let end = html[start..].find("</script>").unwrap();
        let roundtrip: GoalTreeSnapshot =
            serde_json::from_str(&html[start..start + end]).expect("roundtrip JSON");
        assert_eq!(roundtrip.tree.project, "Lantern <v1>");
    }
}
