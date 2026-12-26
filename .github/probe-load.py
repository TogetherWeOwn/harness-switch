import os, subprocess as sp, time, sys, shutil, json
from pathlib import Path
src = Path('crates/harness-switch/src/antigravity.rs')
test = Path('crates/harness-switch/tests/antigravity_probe.rs')
candidate = src.read_text()
base = sp.check_output(['git', 'show', 'HEAD^1:'+str(src)], text=True)
assert 'PROBE_WAIT: Duration = Duration::from_secs(10)' in base
for label, code in [('main', base), ('candidate', candidate)]:
    # CI-only fake CLI. macOS normally rejects added accounts before this point.
    code = code.replace('keyring_is_per_home()?;', 'let _ = keyring_is_per_home;')
    code = code.replace('let listed = probe_lists_planted(program, &probe);', '''
            let start = std::time::Instant::now();
            let listed = probe_lists_planted(program, &probe);
            eprintln!("PROBE {}", start.elapsed().as_secs_f64());''')
    src.write_text(code)
    sp.run(['cargo','build','--locked','--bin','harness-switch'],check=True)
    shutil.copy('target/debug/harness-switch', label)
s = test.read_text().replace('#![cfg(target_os = "linux")]','')
s = s.replace('PathBuf::from(env!("CARGO_BIN_EXE_harness-switch"))','PathBuf::from(std::env::var("BENCH_BIN").unwrap())')
s = s.replace("  printf 'ID  SIZE", """  "$CPU_PY" -c 'import time
end=time.process_time()+0.65
while time.process_time()<end: pass'
  printf 'ID  SIZE""")
s += r'''
#[test]
fn loaded_batch() {
    let sandbox = ProbeSandbox::new("batch");
    let agy = sandbox.agy_path();
    install_script(&agy, &fake_agy_script(true, "load"));
    sandbox.write_config(&agy);
    sandbox.arm_gate();
    let children: Vec<_> = (0..12).map(|_|
        Running(sandbox.wrapper().args(["antigravity", "-p", "hi"]).spawn().unwrap())
    ).collect();
    wait_until("all twelve probes", || sandbox.probe_count()==12);
    sandbox.open_gate();
    for child in children {
        let result=child.output();
        let err=text(&result.stderr);
        let elapsed=err.lines().find_map(|line| line.strip_prefix("PROBE ")).expect(&err);
        let ok=result.status.success() && text(&result.stdout).trim()=="acct=ok";
        println!("RESULT {elapsed} {ok}");
        if !ok { println!("ERROR {err}"); }
    }
    assert_eq!(sandbox.probe_count(),12);
}
'''
test.write_text(s)
build=sp.check_output(['cargo','test','--locked','--test','antigravity_probe','--no-run','--message-format=json'],text=True)
exe=next(x['executable'] for x in map(json.loads,build.splitlines()) if x.get('target',{}).get('name')=='antigravity_probe' and x.get('executable'))
cores=os.cpu_count()
workers=[sp.Popen([sys.executable,'-c','while True: pass']) for _ in range(max(16,4*cores))]
print('cores',cores,'busy workers',len(workers),'CPU seconds per probe 0.65')
try:
    deadline=time.monotonic()+150
    while os.getloadavg()[0] < max(13,cores*2):
        assert time.monotonic()<deadline, os.getloadavg()
        time.sleep(2)
    results={'main':[], 'candidate':[]}
    for i in range(20):
        for label in list(results)[::1 if i%2==0 else -1]:
            load=os.getloadavg()[0]
            assert all(p.poll() is None for p in workers)
            run=sp.run([exe,'--exact','loaded_batch','--nocapture'],env=dict(os.environ,BENCH_BIN=str(Path(label).resolve()),CPU_PY=sys.executable),text=True,stdout=sp.PIPE)
            if run.returncode: print(run.stdout); run.check_returncode()
            batch=[(float(t),ok=='true',load) for line in run.stdout.splitlines() if line.startswith('RESULT ') for _,t,ok in [line.split()]]
            assert len(batch)==12,run.stdout
            results[label]+=batch
            print(label,i+1,'load',load,'passed',sum(x[1] for x in batch),'max',max(batch)[0])
            if not all(x[1] for x in batch): print(run.stdout[:500])
    for label,rows in results.items():
        print('SUMMARY',label,'passed',sum(x[1] for x in rows),'of',len(rows),'max_seconds',max(rows)[0],'load',min(x[2] for x in rows),max(x[2] for x in rows))
    assert all(x[1] for x in results['candidate'])
finally:
    for p in workers: p.kill()
    for p in workers: p.wait()
