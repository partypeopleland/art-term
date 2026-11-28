"""Actual APK, official Runtime and unchanged proxy actor: real bounded queue faults."""
import argparse, base64, hashlib, json, shlex, time, uuid
from connection_pressure import ROOT, Harness, Matrix, LinuxEmulator, OBSERVE
from history_proxy_fixture import ActorBridge
from pathlib import Path
from device import require, wait
p=argparse.ArgumentParser(description=__doc__);p.add_argument('--apk',type=Path,required=True);args=p.parse_args()
run=ROOT/'target/android-regression'/('proxy-pressure-'+uuid.uuid4().hex);run.mkdir(mode=0o700)
h=f=d=s=None;result={'passed':False,'apkSha256':hashlib.sha256(args.apk.read_bytes()).hexdigest(),'recoveries':[]}
try:
 r=run/'runtime';r.mkdir();h=Harness(r,Path('/home/art/.local/share/my-cli/openab-pty/openab-pty'))
 r=run/'proxy';r.mkdir();f=ActorBridge(r,h)
 d=LinuxEmulator('/home/art/Android/Sdk',run/'emulator');d.start_emulator()
 require(hashlib.sha256(args.apk.read_bytes()).hexdigest()==result['apkSha256'],'APK changed during boot')
 d.install(args.apk);d.reverse(int(f.origin.rsplit(':',1)[1]));s=Matrix(d,f,args.apk,run,[]);s.reset();a=s.app
 a.manage();s.add();s.close_manage();s.shell('real-pressure');a.evaluate(OBSERVE)
 def live():return a.evaluate('document.querySelector("[data-testid=link-status]")?.classList.contains("live")===true')
 def marker(value):return s.contains('real-pressure',value)
 def produce(label,count):
  code=f'''import os
for i in range({count}):os.write(1,("\\x1b[32mROW-%05d "%i+"x"*200+"\\x1b[0m\\n").encode())
with open("once-{label}","a") as f:f.write("once\\n")
print("FINISHED_{label}",flush=True)
'''
  s.compose('python3 -c '+shlex.quote("exec(__import__('base64').b64decode("+repr(base64.b64encode(code.encode()).decode())+'))'))
 original=next(x for x in f.attaches if x['name']=='real-pressure')
 before=a.evaluate('window.__pressure.bytes');produce('LIVE',20000)
 wait(lambda:marker('FINISHED_LIVE'),120)
 require(live() and not a.evaluate('window.__pressure.ended'),'normal >4MiB live stream failed with actual proxy')
 received=a.evaluate('window.__pressure.bytes')-before;require(received>4*1024*1024,'large output did not reach native IPC')
 result['liveBytes']=received;print('PASS real proxy >4MiB live output',flush=True)
 for i in range(4):
  # Real wall time and newly ACKed bytes, rather than merely a successful attach.
  time.sleep(32)
  s.compose('printf HEALTHY_'+str(i)+'\\n')
  wait(lambda:marker('HEALTHY_'+str(i)),15);time.sleep(.4)
  previous=len([x for x in f.attaches if x['name']=='real-pressure']);faults=len(f.faults);admin=len(f.admin_calls)
  f.hold_output('real-pressure');produce('FAULT'+str(i),3000)
  wait(lambda:len(f.faults)>faults,20)
  wait(lambda:len([x for x in f.attaches if x['name']=='real-pressure'])>previous,20)
  wait(lambda:live() and marker('FINISHED_FAULT'+str(i)),60)
  attach=[x for x in f.attaches if x['name']=='real-pressure'][-1]
  require(attach['tokenHash']==original['tokenHash'],'fault recovery changed token')
  require(attach['since']>0,'fault recovery did not retain ACK cursor')
  require(len(f.admin_calls)==admin,'fault recovery performed Admin mutation')
  require((h.home/('once-FAULT'+str(i))).read_text()=='once\n','input replayed after queue fault')
  result['recoveries'].append({**f.faults[-1],'sameToken':True,'since':attach['since']})
  print('PASS actual proxy fault/recovery '+str(i+1),flush=True)
 require(any(x.get('queueOverflow') for x in result['recoveries']),'only send timeouts occurred; bounded queue overflow not proven')
 result['passed']=True
except Exception as e:
 result.update(errorType=type(e).__name__,error=str(e)[:240])
 if s and s.app:
  try:result['native']=s.app.evaluate('window.__pressure')
  except Exception:pass
 if d and d.verified:d.screenshot(run/'failed.png')
 raise
finally:
 errors=[]
 for label,obj,method in [('cdp',s.app if s else None,'close'),('android',d if d and d.verified else None,'cleanup'),('proxy',f,'close'),('runtime',h,'close'),('emulator',d,'shutdown')]:
  if obj:
   try:getattr(obj,method)()
   except Exception as e:errors.append(label+':'+type(e).__name__)
 result['cleanupPassed']=not errors
 if errors:result['cleanupErrors']=errors
 (run/'result.json').write_text(json.dumps(result,ensure_ascii=False,indent=2)+'\n');print(run/'result.json',flush=True)
 if errors:raise RuntimeError('owned cleanup failed')
