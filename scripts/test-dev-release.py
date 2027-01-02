#!/usr/bin/env python3
"""Hermetic subprocess release lifecycle against local Git and a fake GitHub server."""
import atexit
import argparse
import copy
import codecs
from contextlib import contextmanager
import hashlib
import inspect
import io
import json
import os
import re
import runpy
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import signal
import secrets
import textwrap
import threading
import unittest
from unittest import mock
import zipfile

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
DEFAULT_DEVREC_TARGET = ROOT / 'target'


def reviewed_policy(root):
    import importlib.util
    sys.path.insert(0, str(root / 'scripts'))
    import release_policy
    spec = importlib.util.spec_from_file_location('release_fixture_classes', root / 'scripts/test-classes.py')
    resolver = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(resolver)
    return release_policy.declaration(root, resolver.catalog_bytes)

GIT = shutil.which('git')
MINISIGN = shutil.which('minisign')
RECORD_STATE = Path('.config/devrec/.devrec')
RECORDS = RECORD_STATE / 'fragments'


def validation_record(path, key, body):
    id_ = 'release-validation-' + key
    path.write_text(json.dumps({
        'schema_version': 1, 'id': id_, 'name': id_, 'kind': 'docs', 'title': id_,
        'metadata': {'family': 'release-validation', 'key': key}, 'body': json.dumps(body),
    }))



def publish_fixture_db(path, value):
    """Publish complete fixture JSON by same-directory atomic replacement."""
    import json
    import os
    from pathlib import Path
    import tempfile

    path = Path(path)
    document = json.dumps(value)
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode='w', encoding='utf-8', dir=path.parent,
                                         prefix=path.name + '.', suffix='.tmp',
                                         delete=False) as stream:
            temporary = Path(stream.name)
            stream.write(document)
        os.replace(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def fixture_db_lock(path):
    """Serialize fixture read/modify/write transactions, not just JSON replacement."""
    import fcntl
    lock = open(str(path) + '.lock', 'a')
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
    except BaseException:
        lock.close()
        raise
    return lock


@contextmanager
def fixture_transaction(path):
    """Serialize every admitted read/modify/publish on a stable lock inode."""
    import fcntl
    import json
    import os
    import time
    from pathlib import Path

    path = Path(path)
    with fixture_db_lock(path) as lock:
        try:
            value = json.loads(path.read_text())
            marker = os.environ.get('FIXTURE_TRANSACTION_READY')
            if marker:
                Path(marker).touch()
                while not Path(marker + '.release').exists():
                    time.sleep(.01)
            yield value
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)


def fixture_barrier(path, args, command='git'):
    """Hold a read-only request or observe a response, then wait outside the lock."""
    import json
    import os
    import time
    from pathlib import Path

    driver = os.getppid()
    if not os.environ.get('FIXTURE_RUN_STATE'):
        return
    path = Path(path)
    state_path = Path(os.environ['FIXTURE_RUN_STATE'])
    if not state_path.exists():
        return
    state = json.loads(state_path.read_text())
    data = json.loads(path.read_text())
    stage = data.get('barrier_stage')
    generation = data.get('control_generation', 0)
    validation = stage == 'validation'
    if validation:
        # execute(): validate -> reconcile_branch -> find_pr -> recheck before push.
        # Hold find_pr BEFORE running it, never claim its response was consumed.
        expected = ['pr', 'list', '--head', state.get('plan', {}).get('branch'),
                    '--state', 'all', '--json',
                    'number,url,state,isDraft,headRefOid,baseRefName,mergeCommit,isCrossRepository,labels',
                    '--repo', state.get('plan', {}).get('repo')]
        if (command != 'gh' or args != expected or state.get('stage') != 'validation'
                or state.get('status') != 'complete'
                or state.get('receipts', {}).get('validation', {}).get('status') != 'complete'
                or any(k in state.get('receipts', {})
                       for k in ('branch', 'pr', 'checks', 'merge', 'publication'))):
            return
        # Reserve fresh evidence from current fixture state, without fabricating
        # a completed response. The parent-controlled wait is below this lock.
        with fixture_transaction(path) as current:
            if (current.get('barrier_stage') != stage
                    or current.get('control_generation', 0) != generation):
                return
            sequence = current.get('observation_sequence', 0) + 1
            current['observation_sequence'] = sequence
            publish_fixture_db(path, current)
        events = [{'sequence': sequence}]
        observed = True
    elif not (command == 'git' and 'show' in args
              and args[-1].endswith(':scripts/release-observation.py')):
        return
    if not validation:
        events = [e for e in data.get('observations', [])
                  if e['driver'] == driver and e['generation'] == generation
                  and e.get('candidate') == state.get('candidate')
                  and e.get('token') == os.environ.get('FIXTURE_DRIVER_TOKEN')]
    if validation:
        pass
    elif state.get('status') != 'waiting' or state.get('stage') != stage:
        return
    elif stage == 'checks':
        control = data.get('barrier_check', 'pending')
        observed = any(
            (control == 'pending' and e['kind'] == 'ci' and e['checks'] == 'pending')
            or (control == 'fast' and e['kind'] == 'plan' and e.get('profile') == 'fast'
                and e.get('labels') == [] and e.get('run_id') == 10)
            or (control == 'missing' and e['kind'] == 'artifacts' and e.get('missing')
                and e.get('run_id') == 20)
            for e in events)
    elif stage == 'merge':
        observed = (data.get('effects', []).count('merge') == 1
                    and any(e['kind'] == 'pr' and e['pr'] == 'OPEN' for e in events))
    elif stage == 'publication' and data.get('barrier_publication') == 'untagged':
        observed = any(e['kind'] == 'signing' for e in events)
    elif stage == 'publication':
        observed = (any(e['kind'] == 'signing' and e['signing'] is None for e in events)
                    and any(e['kind'] == 'releases' and e['assets'] > 0 for e in events))
    else:
        observed = False
    if not observed:
        return
    # For other stages this next command proves consumption of the response.
    # Validation instead holds the first post-validation PR request unfinished.
    marker = Path(str(path) + '.barrier-' + str(driver) + '-' + stage + '-' + str(generation))
    evidence = {'identity': state['identity'], 'sequence': events[-1]['sequence'],
                'token': os.environ.get('FIXTURE_DRIVER_TOKEN'),
                'driver': driver, 'generation': generation,
                'candidate': state.get('candidate')}
    if validation:
        evidence.update(kind='held-request', command=[command, *args],
                        validation=state['receipts']['validation'])
    publish_fixture_db(marker, evidence)
    # Parent exit also releases a marker published after cleanup's enumeration.
    while (os.getppid() == driver
           and not Path(str(marker) + '.release').exists()):
        time.sleep(.01)


# Every writer shares the same locked transaction and atomic publisher.
FIXTURE_DB_HELPER = ('from contextlib import contextmanager\n' + inspect.getsource(publish_fixture_db)
                     + inspect.getsource(fixture_db_lock) + inspect.getsource(fixture_transaction) + inspect.getsource(fixture_barrier))
FAKE_COMMAND = r'''
ci_run_id=d.get('ci_run_id',10)
def save():
 publish_fixture_db(f,d)
def crash(effect,when):
 if d.get('crash')==effect+':'+when:
  d['crash']=''; save(); sys.exit(55)
def effect(key,action):
 crash(key,'before'); action(); d.setdefault('effects',[]).append(key); save(); crash(key,'after')
def record(value, kind=None):
 if os.environ.get('FIXTURE_RUN_STATE'):
  kind=kind or ('pr' if a[:2]==['pr','list'] and a[a.index('--head')+1].startswith('release/v') else
        'ci' if a[0]=='api' and any(x in a[1] for x in ('actions/runs/10', 'actions/runs/20', 'actions/workflows/ci.yml/runs')) else
        'signing' if a[0]=='api' and a[1].startswith('repos/o/r/actions/runs/1/jobs?') else
        'releases' if a[0]=='api' and 'releases?' in a[1] else 'other')
  if kind != 'other':
   state_path=Path(os.environ['FIXTURE_RUN_STATE'])
   candidate=d.get('pr',{}).get('headRefOid')
   if candidate is None and state_path.exists(): candidate=json.loads(state_path.read_text()).get('candidate')
   rows=(value.get('workflow_runs',[]) if isinstance(value,dict) else [])
   pending=any(r.get('status')=='in_progress' for r in rows)
   events=d.setdefault('observations',[])
   events.append({'sequence':d.get('observation_sequence',0)+1,'driver':os.getppid(),
                  'generation':d.get('control_generation',0),'kind':kind,
                  'token':os.environ.get('FIXTURE_DRIVER_TOKEN'),
                  'candidate':candidate,
                  'run_id':globals().get('observed_run_id'),
                  'attempt':globals().get('attempt'),
                  'profile':value.get('profile') if kind=='plan' else None,
                  'labels':globals().get('labels') if kind=='plan' else None,
                  'missing':not value.get('artifacts') if kind=='artifacts' else None,
                  'checks':'pending' if pending else 'complete',
                  'pr':value[0].get('state') if kind=='pr' and value else None,
                  'signing':next((j.get('conclusion') for j in value.get('jobs',[]) if j['name']=='sign and publish'),None) if kind=='signing' else None,
                  'assets':sum(len(r.get('assets',[])) for r in value) if kind=='releases' else 0})
   d['observation_sequence']=events[-1]['sequence'];d['observations']=events[-64:];save()
def out(value, kind=None):
 record(value, kind)
 print(json.dumps(value)); sys.exit(0)
if name=='git':
 if ('ls-remote' in a and a[-1].startswith('refs/heads/release/v')
     and d.get('fail_branch_lookup_after_validation') and d.get('gate_runs')):
  print('fixture branch lookup failed after validation',file=sys.stderr);sys.exit(56)
 key = 'push' if 'push' in a else ('prepare' if 'commit-tree' in a else '')
 if key: crash(key,'before')
 if key=='push' and d.get('compete_before_push'):
  ref = a[-1].split(':', 1)[1]
  subprocess.run([os.environ['REAL_GIT'], '--git-dir', d['remote'],
                  'update-ref', ref, 'refs/heads/main', ''], check=True)
 p=subprocess.run([os.environ['REAL_GIT'],*a],capture_output=True)
 sys.stdout.buffer.write(p.stdout); sys.stderr.buffer.write(p.stderr)
 sys.stdout.buffer.flush()
 if p.returncode: d['last_git_error']=p.stderr.decode();save()
 if key=='push' and '--porcelain' in a:
  d['push_result']={'exit':p.returncode,'porcelain':p.stdout.decode()};save()
 if key and p.returncode==0:
  if key!='push' or not any(line.startswith(b'=\t') for line in p.stdout.splitlines()):
   d.setdefault('effects',[]).append(key);save()
  crash(key,'after')
 sys.exit(p.returncode)
if name=='cargo':
 if a==['--version']: print('cargo test');sys.exit(0)
 if a!=['update','--workspace','--offline','--quiet']: sys.exit(98)
 effect('metadata',lambda:None);sys.exit(0)
if name=='rustc': print('rustc 1.88.0 test');sys.exit(0)
if name=='minisign':
 if d.get('bad_signature'): sys.exit(1)
 os.execv(os.environ['REAL_MINISIGN'], [os.environ['REAL_MINISIGN'], *a])
if name in ('npx','make'): sys.exit(98)
if name!='gh': sys.exit(99)
if a[:2]==['pr','checks'] and '--help' in a:
 d['capability_probes']=d.get('capability_probes',0)+1;save()
 mode=d.get('gh_capability','supported')
 if mode=='error': print('credential=secret-fixture',file=sys.stderr);sys.exit(1)
 print('FLAGS\n      --required   Show required checks')
 if mode!='2.46.0': print('      --json fields   Output JSON\n\nJSON FIELDS\n  '+('name, link' if mode=='missing_bucket' else 'name, bucket, link')+'\n\nLEARN MORE')
 sys.exit(0)
if a[0]=='api':
 request=a[1].replace('{owner}/{repo}','o/r')
 d.setdefault('api_requests',[]).append(request);save()
 if request=='repos/o/r/':
  print('HTTP 404: malformed repository endpoint',file=sys.stderr);sys.exit(1)
 if request=='repos/o/r': out({'full_name':'o/r','owner':d.get('repo_owner',{'id':42,'type':'User','login':'o'}),'permissions':{'push':not d.get('deny')}})
 endpoint=request.split('repos/o/r/',1)[1]
 if endpoint.startswith('actions/secrets'):
  rows=d.get('secret_rows',[{'name':n} for n in ([] if d.get('no_secrets') else (['MINISIGN_SECRET_KEY'] if d.get('no_pin') else ['MINISIGN_SECRET_KEY','RELEASE_PIN_TOKEN']))])
  page=int(endpoint.split('page=')[-1]);batch=rows[(page-1)*100:page*100]
  if d.get('secret_duplicate') and page==2: batch=[rows[0]]
  if d.get('secret_missing_page') and page==2: sys.exit(1)
  if d.get('secret_partial') and page==1: batch=batch[:30]
  response={'total_count':len(rows),'secrets':batch}
  if d.get('secret_missing_total'): response.pop('total_count')
  if d.get('secret_changing_total') and page==2: response['total_count']+=1
  out(response)
 if endpoint.startswith('labels'): out([] if d.get('no_label') else [{'name':'release:fast'},{'name':'release:full'}])
 if endpoint.startswith('releases/'):
  out(next(r for r in d['releases'] if str(r['id'])==endpoint.split('/')[1]))
 if endpoint.startswith('releases'):
  rows=d.get('releases',[]);page=int(endpoint.split('page=')[-1]);batch=rows[(page-1)*100:page*100]
  if d.get('release_missing_page') and page==2: sys.exit(1)
  if d.get('release_duplicate') and page==2: batch=[rows[0]]
  if d.get('release_malformed') and page==2: batch=[{'tag_name':'v2.0.0'}]
  if d.get('release_partial') and page==1: batch=batch[:30]
  if '--include' in a:
   print('HTTP/2.0 200 OK')
   links=[]
   if not d.get('release_no_link'):
    if page*100<len(rows): links.append('<https://api.github.com/repos/o/r/releases?per_page=100&page='+str(page+1)+'>; rel="next"')
    if page>1: links.append('<https://api.github.com/repos/o/r/releases?per_page=100&page='+str(page-1)+'>; rel="prev"')
    if page*100<len(rows): links.append('<https://api.github.com/repos/o/r/releases?per_page=100&page='+str((len(rows)+99)//100)+'>; rel="last"')
    if page>1: links.append('<https://api.github.com/repos/o/r/releases?per_page=100&page=1>; rel="first"')
    if page==2 and d.get('release_omit_later_next'): links=[link for link in links if 'rel="next"' not in link and 'rel="last"' not in link]
   if links: print('Link: '+', '.join(links))
   print()
  if d.get('release_change_after_read'):
   batch=[dict(row) for row in batch]
   d['releases'][0]['draft']=not d['releases'][0].get('draft',False)
   d['release_change_after_read']=False;save()
  if d.get('release_stale_after_create') and batch and batch[0]['draft']:
   batch=[];d['release_stale_after_create']=False;save()
  out(batch)
 if endpoint.startswith('rules/branches/main'): out([] if d.get('no_strict') else [{'type':'required_status_checks','ruleset_id':1,'ruleset_source_type':'Repository','parameters':{'strict_required_status_checks_policy':bool(d.get('strict_policy',False)),'required_status_checks':[{'context':'validation / lint'}]}}])
 if endpoint=='rulesets/1': out({'enforcement':'active','bypass_actors':d['bypass_actors'] if 'bypass_actors' in d else ([{}] if d.get('bypass') else [])})
 if endpoint=='actions/workflows/release.yml': out({'id':339974639,'path':'.github/workflows/release.yml'})
 if endpoint=='actions/workflows/ci.yml': out({'id':339965080,'state':'disabled_manually' if d.get('ci_disabled') else 'active','path':'.github/workflows/ci.yml'})
 if endpoint.startswith('actions/artifacts?'):
  rows=d.get('bundles',[]);out({'total_count':len(rows),'artifacts':rows})
 if endpoint=='actions/runs/1': out({'workflow_id':d.get('bundle_workflow_id',339974639),'head_sha':d['merged'],'path':d.get('bundle_path','.github/workflows/release.yml'),'event':'push'})
 if (endpoint.startswith(('actions/workflows/ci.yml/runs','actions/runs/10','actions/runs/20','git/commits/')) or (endpoint.startswith('actions/artifacts/') and endpoint.endswith('/zip'))):
  import importlib.util,io,zipfile
  observed_run_id=ci_run_id
  archive_attempt=None
  if endpoint.startswith('actions/runs/'): observed_run_id=int(endpoint.split('/')[2])
  if endpoint.startswith('actions/artifacts/'):
   artifact_id=int(endpoint.split('/')[2]);observed_run_id=artifact_id//1000;archive_attempt=artifact_id%1000

  pr=d['pr'];head=pr['headRefOid'];base=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'rev-parse',head+'^'],text=True).strip()
  tree=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'rev-parse',head+'^{tree}'],text=True).strip()
  if not d.get('ci_merge'):
   env={**os.environ,'GIT_AUTHOR_NAME':'Test','GIT_AUTHOR_EMAIL':'test@example.invalid','GIT_COMMITTER_NAME':'Test','GIT_COMMITTER_EMAIL':'test@example.invalid'}
   d['ci_merge']=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'commit-tree',tree,'-p',base,'-p',head,'-m','test merge'],env=env,text=True).strip();save()
  spec=importlib.util.spec_from_file_location('classes',Path(d['source'])/'scripts/test-classes.py');resolver=importlib.util.module_from_spec(spec);spec.loader.exec_module(resolver)
  labels=[] if observed_run_id==10 and d.get('ci_prior_run') else d.get('ci_plan_labels',[x['name'] for x in pr['labels']])
  plan=resolver.resolve(labels,'release_pr',d['ci_merge'],d['pr_branch'][len('release/v'):]);plan.update(d.get('ci_plan_override',{}))
  if endpoint.startswith('git/commits/'):
   row={'sha':d['ci_merge'],'tree':{'sha':tree},'parents':[{'sha':base},{'sha':head}]};row.update(d.get('ci_commit_override',{}));out(row)
  attempt=archive_attempt or (1 if observed_run_id==10 and d.get('ci_prior_run') else d.get('ci_attempt',1))
  buf=io.BytesIO()
  with zipfile.ZipFile(buf,'w') as z:
   info=zipfile.ZipInfo('plan.json');z.writestr(info,json.dumps(plan))
  archive=buf.getvalue()
  if endpoint.startswith('actions/artifacts/'):
   record(plan, 'plan');sys.stdout.buffer.write(archive);sys.exit(0)
  if '/artifacts?' in endpoint:
   missing=d.get('ci_plan_missing') and not (observed_run_id==10 and d.get('ci_superseded'))
   rows=[] if missing else [{'id':observed_run_id*1000+d.get('artifact_attempt',attempt),'name':'validation-plan-'+str(observed_run_id)+'-'+str(d.get('artifact_attempt',attempt)),'expired':False,'digest':(d.get('plan_digest') or 'sha256:'+hashlib.sha256(archive).hexdigest()),'workflow_run':{'id':observed_run_id,'head_sha':head}}]
   d.setdefault('ci_plan_reads',[]).append({'run_id':observed_run_id,'profile':plan['profile'],'missing':not rows});save()
   out({'total_count':len(rows)+(1 if d.get('ci_artifacts_partial_page') else 0),'artifacts':rows}, 'artifacts')
  state='pass' if observed_run_id==10 and d.get('ci_superseded') else d.get('checks','pass')
  status='in_progress' if state=='pending' else 'completed'
  row={'id':observed_run_id,'workflow_id':339965080,'run_attempt':attempt,'head_sha':head,'head_branch':d['pr_branch'],'path':'.github/workflows/ci.yml','event':'pull_request','status':status,'conclusion':{'pass':'success','fail':'failure','cancel':'cancelled','skip':'skipped'}.get(state),'pull_requests':[{'number':pr['number'],'head':{'sha':head},'base':{'ref':'main','sha':base}}]}
  row.update(d.get('ci_override',{}))
  if endpoint=='actions/runs/'+str(observed_run_id):
   if d.get('rerun_during_read'): row['run_attempt']+=1
   out(row)
  if endpoint.startswith('actions/workflows/ci.yml/runs'):
   prior={**row,'id':10,'run_attempt':1}
   if d.get('ci_superseded'): prior.update(status='completed',conclusion='success')
   rows=[] if d.get('ci_missing') else ([prior] if d.get('ci_prior_run') else [])+[row];out({'total_count':len(rows)+(1 if d.get('ci_runs_partial_page') else 0),'workflow_runs':rows})
  names=['validation / resolve','validation / lint']
  names += ['validation / '+n+' (ubuntu-latest)' for n in ['base','check']+['class '+c for c in plan['selected']]]
  hosted=resolver.catalog()['hosted_checks'];names += ['validation / '+n for n in hosted]
  jobs=[{'id':i+1,'name':n,'head_sha':head,'run_id':observed_run_id,'run_attempt':(d.get('job_attempt') if d.get('job_attempt') is not None else attempt),'status':'completed','conclusion':'skipped' if n.removeprefix('validation / ') in hosted and hosted[n.removeprefix('validation / ')] not in plan['selected'] else 'success'} for i,n in enumerate(names)]
  if d.get('native_reference'):
   running=d['native_reference']=='in_progress'
   jobs.append({**jobs[0],'id':900,'name':'afl-native-reference / Offline reference (macos-latest)',
                'status':'in_progress' if running else 'completed','conclusion':None if running else d['native_reference']})
  if d.get('job_attempt') is None:
   for j in jobs: j.pop('run_attempt') # Documented REST shape binds attempt via endpoint.
  if d.get('ci_duplicate'): jobs.append({**jobs[0],'id':999})
  if d.get('ci_partial'): jobs.pop(0)
  jobs=[j for j in jobs if j['name']!=d.get('missing_job')]
  if d.get('ci_skipped'): jobs[0]['conclusion']='skipped'
  if d.get('skip_job'):
   for j in jobs:
    if j['name']==d['skip_job']: j['conclusion']='skipped'
  if d.get('ci_paginated'):
   # More than one page, with the mandatory telemetry-runtime job on the last page.
   jobs=jobs[:-1]+[{**jobs[0],'id':100+i,'name':'foreign '+str(i)} for i in range(100-len(jobs)+1)]+jobs[-1:]
   page=int(endpoint.split('page=')[-1]);out({'total_count':len(jobs),'jobs':jobs[(page-1)*100:page*100]})
  if d.get('new_run_during_read'):
   d.update(ci_run_id=20,ci_prior_run=True,ci_superseded=True,checks=d.pop('new_run_during_read'));save()
  out({'total_count':len(jobs)+(1 if d.get('ci_partial_page') else 0),'jobs':jobs})
 if endpoint.startswith('actions/workflows'): out({'workflow_runs':[{'id':d.get('release_run_id',1),'head_sha':d['merged'],'status':d.get('workflow_status','in_progress'),'conclusion':'failure'}]})
 if endpoint.startswith('actions/runs'): out({'jobs':d.get('jobs',[{'name':'sign and publish','conclusion':'success'},{'name':'pin the release in .af/af.lock','conclusion':'failure'}])})
if a[:2]==['run','download']:
 import shutil
 shutil.copytree(d['bundle_dir'],a[a.index('--dir')+1],dirs_exist_ok=True);sys.exit(0)
if a[:2]==['pr','list']:
 head=a[a.index('--head')+1]
 if head.startswith('release/pin-'): out(d.get('pins',[]))
 out([d['pr']] if d.get('pr') and d.get('pr_branch') == head else [])
if a[:2]==['pr','create']:
 def create():
  head=a[a.index('--head')+1]
  sha=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'rev-parse','refs/heads/'+head],text=True).strip()
  d['pr_branch']=head
  d.pop('ci_merge',None)
  labels=[{'name':a[a.index('--label')+1]}] if '--label' in a else []
  d['pr']={'number':1,'url':'https://example.test/pr/1','state':'OPEN','isDraft':'--draft' in a,'headRefOid':sha,'baseRefName':'main','mergeCommit':None,'isCrossRepository':False,'labels':labels}
  d.setdefault('pr_ops',[]).append(['create', '--draft' if '--draft' in a else 'ready', [l['name'] for l in labels]])
 effect('pr',create);print('https://example.test/pr/1');sys.exit(0)
if a[:2]==['pr','edit']:
 def edit():
  if '--add-label' in a:
   name=a[a.index('--add-label')+1]
   if all(l['name']!=name for l in d['pr']['labels']):
    d['pr']['labels'].append({'name':name})
   d.setdefault('pr_ops',[]).append(['edit', name])
 effect('pr_label',edit);sys.exit(0)
if a[:2]==['pr','ready']:
 def ready():
  d['pr']['isDraft']=False
  d.setdefault('pr_ops',[]).append(['ready'])
 effect('pr_ready',ready);sys.exit(0)
if a[:2]==['pr','checks']:
 if d.get('formal_checks') is None:
  print('no required checks reported on the release branch',file=sys.stderr);sys.exit(1)
 out([{'name':'gate','bucket':d['formal_checks'],'link':'https://example.test/check'}])
if a[:2]==['pr','merge']:
 def merge():
  head=d['pr']['headRefOid']
  base=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'rev-parse',head+'^'],text=True).strip()
  env={**os.environ,'GIT_AUTHOR_NAME':'Test','GIT_AUTHOR_EMAIL':'test@example.invalid','GIT_COMMITTER_NAME':'Test','GIT_COMMITTER_EMAIL':'test@example.invalid'}
  race=d.get('race_merge')
  race_blob=None
  if race:
   if race=='tree':
    race_blob=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'hash-object','-w','--stdin'],input='concurrent main change\n',text=True).strip()
    entries=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'ls-tree',base],text=True)
    tree=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'mktree'],input=entries+'100644 blob '+race_blob+'\tRACE.txt\n',text=True).strip()
   else:
    tree=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'rev-parse',base+'^{tree}'],text=True).strip()
   moved=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'commit-tree',tree,'-p',base,'-m','concurrent main'],env=env,text=True).strip()
   subprocess.check_call([os.environ['REAL_GIT'],'--git-dir',d['remote'],'update-ref','refs/heads/main',moved])
  main=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'rev-parse','refs/heads/main'],text=True).strip()
  if main!=base and d.get('strict_policy'): sys.exit(1) # server-enforced strict freshness
  if d.get('defer_merge'): return
  if main!=base:
   if race_blob is not None:
    entries=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'ls-tree',head],text=True)
    merged_tree=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'mktree'],input=entries+'100644 blob '+race_blob+'\tRACE.txt\n',text=True).strip()
   else:
    merged_tree=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'rev-parse',head+'^{tree}'],text=True).strip()
   sha=subprocess.check_output([os.environ['REAL_GIT'],'--git-dir',d['remote'],'commit-tree',merged_tree,'-p',main,'-m','squash merge onto advanced main'],env=env,text=True).strip()
  else:
   sha=d['pr']['headRefOid']
  d['pr']['state']='MERGED';d['pr']['mergeCommit']={'oid':sha};d['merged']=sha
  subprocess.check_call([os.environ['REAL_GIT'],'--git-dir',d['remote'],'update-ref','refs/heads/main',sha])
 effect('merge',merge);sys.exit(0)
if a[:2]==['release','create']:
 def create_release():
  d['releases']=[{'id':1,'tag_name':a[2],'target_commitish':a[a.index('--target')+1], 'draft':True,'assets':[]}]
 effect('create-release',create_release);sys.exit(0)
if a[:2]==['release','upload']:
 def upload():
  import shutil
  path=Path(a[3]);shutil.copyfile(path,Path(d['assets'])/path.name)
  next(r for r in d['releases'] if r['tag_name']==a[2])['assets'].append({'name':path.name})
 effect('upload',upload);sys.exit(0)
if a[:2]==['release','edit']:
 def publish(): next(r for r in d['releases'] if r['tag_name']==a[2])['draft']=False
 effect('publish',publish);sys.exit(0)
if a[:2]==['release','download']:
 def download():
  name=a[a.index('--pattern')+1];directory=Path(a[a.index('--dir')+1]);directory.mkdir(exist_ok=True)
  (directory/name).write_bytes((Path(d['assets'])/name).read_bytes())
 effect('download',download);sys.exit(0)
print('unsupported fake request '+str(a),file=sys.stderr);sys.exit(98)
'''


def _python_shebang():
    python = Path(sys.executable).resolve(strict=True)
    line = '#!' + str(python) + ' -IS\n'
    if len(line.encode()) > 127 or any(c.isspace() for c in str(python)):
        return '#!/usr/bin/env python3\n'
    return line


FAKE = (_python_shebang() + FIXTURE_DB_HELPER + r'''
import hashlib,json,os,subprocess,sys,time
from pathlib import Path
name=Path(sys.argv[0]).name
a=sys.argv[1:]
f=Path(os.environ['FAKE_DB'])
if name=='gh':
 if a[:2]==['pr','list']: fixture_barrier(f,a,command='gh')
 if os.environ.get('FAKE_DELAY'): time.sleep(float(os.environ['FAKE_DELAY']))
if name=='git':
 fixture_barrier(f,a)
 if 'fetch' in a and 'origin' in a: time.sleep(float(os.environ.get('FAKE_GIT_FETCH_DELAY','0')))
with fixture_transaction(f) as d:
''' + textwrap.indent(FAKE_COMMAND, ' '))


def write_fixture_executables(directory):
    directory.mkdir()
    for name in ('git', 'gh', 'cargo', 'rustc', 'minisign', 'npx', 'make'):
        path = directory / name
        path.write_text(FAKE)
        path.chmod(0o755)


def write_fast_fixture_shims(directory):
    """Lightweight /bin/sh dispatchers that bypass Python startup for unintercepted calls."""
    directory.mkdir()
    shims = {
        'rustc': "#!/bin/sh\necho 'rustc 1.88.0 test'\n",
        'npx': '#!/bin/sh\nexit 98\n',
        'make': '#!/bin/sh\nexit 98\n',
        'cargo': (
            '#!/bin/sh\n'
            'if [ "$#" -eq 1 ] && [ "$1" = "--version" ]; then\n'
            "  echo 'cargo test'\n"
            '  exit 0\n'
            'fi\n'
            'exec "$FAKE_PY_BIN/cargo" "$@"\n'
        ),
        'git': (
            '#!/bin/sh\n'
            'for a in "$@"; do\n'
            '  case "$a" in\n'
            '    push|commit-tree|ls-remote)\n'
            '      exec "$FAKE_PY_BIN/git" "$@" ;;\n'
            '    fetch)\n'
            '      if [ -n "${FAKE_GIT_FETCH_DELAY:-}" ]; then\n'
            '        exec "$FAKE_PY_BIN/git" "$@"\n'
            '      fi ;;\n'
            '    show)\n'
            '      if [ -n "${FIXTURE_RUN_STATE:-}" ]; then\n'
            '        exec "$FAKE_PY_BIN/git" "$@"\n'
            '      fi ;;\n'
            '  esac\n'
            'done\n'
            'exec "$REAL_GIT" "$@"\n'
        ),
    }
    for name, content in shims.items():
        path = directory / name
        path.write_text(content)
        path.chmod(0o755)


def write_fixture_gate(path):
    path.write_text('#!' + sys.executable + '\n' + FIXTURE_DB_HELPER +
                    'import json,os,sys\nfrom pathlib import Path\n'
                    'p=os.environ["FAKE_DB"]\n'
                    'with fixture_transaction(p) as d:\n'
                    ' d["gate_runs"]=d.get("gate_runs",0)+1;publish_fixture_db(p,d)\n'
                    'import subprocess\n'
                    'subprocess.run([sys.executable,"-I","scripts/release-contract.py"],check=True)\n'
                    'sys.exit(9 if d.get("gate_fail") else 0)\n')
    path.chmod(0o755)


def run_with_push_fault():
    """Inject controller faults while all Git transport still runs against the real remote."""
    import json
    import os
    from pathlib import Path
    import runpy
    import subprocess
    import sys
    import time
    import types
    from unittest import mock

    mode, state_path, *args = sys.argv[1:]
    state_path = Path(state_path)
    sys.argv = ['dev', *args]
    sys.dont_write_bytecode = True
    main = runpy.run_path('scripts/dev-release.py')['main']
    clock = 0
    main.__globals__['time'] = types.SimpleNamespace(
        monotonic=lambda: clock, time=time.time, strftime=time.strftime, gmtime=time.gmtime)
    real_run = subprocess.run
    branch_reads = 0
    first_lookup = mode in ('first-lookup', 'first-lookup-interrupt')

    def push_foreign(state, ref):
        assert 'branch' not in state['receipts']
        real_run([os.environ['REAL_GIT'], '--git-dir',
                  str(state_path.parent / 'repository.git'), 'push',
                  state['plan']['remote'], state['candidate'] + ':' + ref],
                 check=True, capture_output=True)

    def invoke(argv, **kwargs):
        nonlocal clock, branch_reads
        if first_lookup and branch_reads and argv[:4] == ['gh', 'pr', 'list', '--head']:
            # execute() has consumed the first branch lookup and is about to look up the PR.
            state = json.loads(state_path.read_text())
            assert branch_reads == 1 and argv[4] == state['plan']['branch']
            assert state['receipts']['validation']['status'] == 'complete'
            state_path.with_name('first-lookup.json').write_text(json.dumps(state))
            push_foreign(state, 'refs/heads/' + state['plan']['branch'])
            if mode == 'first-lookup-interrupt':
                raise KeyboardInterrupt()
        push = argv[0] == 'git' and 'push' in argv
        if push and mode == 'interrupt':
            state = json.loads(state_path.read_text())
            assert state['receipts']['branch']['status'] == 'intent'
            raise KeyboardInterrupt()
        result = real_run(argv, **kwargs)
        if mode == 'timeout':
            if argv[:2] == ['cargo', 'update']:
                # Deliberately slow preparation, under the normal driver budget.
                clock += 7200
            if push:
                assert clock == 7200 and result.returncode == 0
                clock = main.__globals__['DRIVER_DEADLINE']
                raise subprocess.TimeoutExpired(argv, kwargs['timeout'])
        if ((first_lookup or mode == 'compete') and argv[0] == 'git' and 'ls-remote' in argv
                and argv[-1].startswith('refs/heads/release/v') and state_path.exists()):
            state = json.loads(state_path.read_text())
            if state['receipts'].get('validation', {}).get('status') == 'complete':
                assert argv[-1] == 'refs/heads/' + state['plan']['branch']
                branch_reads += 1
                if branch_reads == 1 and first_lookup:
                    assert result.returncode == 0 and not result.stdout
                if branch_reads == 2 and mode == 'compete':
                    # The final lookup really observed absence. The competitor
                    # acts before the controller receives that result or saves intent.
                    assert result.returncode == 0 and not result.stdout
                    push_foreign(state, argv[-1])
        return result

    with mock.patch.object(subprocess, 'run', side_effect=invoke):
        sys.exit(main())


def fixture_data(path, **changes):
    if not changes:
        return json.loads(path.read_text())
    with fixture_transaction(path) as value:
        value.update(changes)
        if 'barrier_stage' in value:
            value['control_generation'] = value.get('control_generation', 0) + 1
        publish_fixture_db(path, value)
        return value


class FixtureDatabase(unittest.TestCase):
    """Actual fixture writers, without ReleaseCLI's real Git lifecycle setup."""

    def setUp(self):
        # Install before constructing fixtures: any accidental Git setup or other
        # child launch fails, including check_output calls through Popen.
        for target in ('subprocess.Popen', 'os.system', 'os.posix_spawn', 'os.posix_spawnp'):
            if target.startswith('os.') and not hasattr(os, target.split('.')[1]):
                continue
            patcher = mock.patch(target, side_effect=AssertionError('child launch forbidden'))
            patcher.start()
            self.addCleanup(patcher.stop)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name)
        self.db = self.base / 'github.json'
        publish_fixture_db(self.db, {'complete': 'old document'})
        self.bin = self.base / 'bin'
        write_fixture_executables(self.bin)
        self.gate = self.base / 'verify.sh'
        write_fixture_gate(self.gate)
        self.env = {'FAKE_DB': str(self.db), 'REAL_GIT': GIT or '/forbidden/git'}

    def tearDown(self):
        self.assertFalse(list(self.base.rglob('.git')))
        self.assertFalse((self.base / 'source').exists())
        self.assertFalse((self.base / 'remote.git').exists())

    def test_child_launch_guard_rejects_real_git_setup(self):
        # ReleaseCLI.setUp starts with git init through check_output. The same
        # launch here must fail before Git can create a repository or a child.
        with self.assertRaisesRegex(AssertionError, 'child launch forbidden'):
            subprocess.check_output([self.env['REAL_GIT'], 'init', str(self.base / 'source')])

    def test_failed_publication_preserves_old_document_and_cleans_temp(self):
        old = fixture_data(self.db)
        with mock.patch('os.replace', side_effect=OSError('controlled failure')):
            with self.assertRaisesRegex(OSError, 'controlled failure'):
                publish_fixture_db(self.db, {'complete': 'new document'})
        self.assertEqual(fixture_data(self.db), old)
        self.assertEqual(list(self.base.glob('github.json.*.tmp')), [])

    def test_original_truncate_and_dump_fails_polling_oracle(self):
        old = fixture_data(self.db)
        with self.db.open('w') as stream:
            with self.assertRaises(json.JSONDecodeError):
                fixture_data(self.db)
            json.dump(old, stream)
        self.assertEqual(fixture_data(self.db), old)

    def test_controller_update_waits_for_fake_read_modify_write(self):
        # Force the controller to update after gh read the old snapshot but
        # before its API observation is saved. Atomic replacement alone loses
        # that update; the transaction lock must retain both writers' evidence.
        attempted = threading.Event()
        finished = threading.Event()
        errors = []
        original_lock = fixture_db_lock
        original_replace = os.replace
        controller = None

        def controller_lock(path):
            attempted.set()
            return original_lock(path)

        def update():
            try:
                fixture_data(self.db, ci_plan_missing=False, ci_run_id=20)
            except BaseException as error:
                errors.append(error)
            finally:
                finished.set()

        def replace(source, destination):
            nonlocal controller
            if threading.current_thread() is threading.main_thread():
                controller = threading.Thread(target=update)
                controller.start()
                self.assertTrue(attempted.wait(5), 'controller never attempted its transaction')
                import fcntl
                with open(str(self.db) + '.lock', 'a') as probe:
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.assertFalse(finished.is_set())
            return original_replace(source, destination)

        try:
            with mock.patch.dict(os.environ, self.env), \
                    mock.patch.object(sys, 'argv', [str(self.bin / 'gh'), 'api', 'repos/o/r']), \
                    mock.patch(__name__ + '.fixture_db_lock', side_effect=controller_lock), \
                    mock.patch('os.replace', side_effect=replace), mock.patch('sys.stdout'):
                with self.assertRaises(SystemExit) as stopped:
                    runpy.run_path(str(self.bin / 'gh'), run_name='__main__')
                self.assertEqual(stopped.exception.code, 0)
        finally:
            if controller is not None:
                controller.join(timeout=5)
        self.assertTrue(finished.is_set(), 'controller remained blocked after fake exit')
        self.assertEqual(errors, [])
        value = fixture_data(self.db)
        self.assertEqual(value['api_requests'], ['repos/o/r'])
        self.assertEqual(value['ci_run_id'], 20)
        self.assertFalse(value['ci_plan_missing'])

    def test_stage_failure_reports_persisted_state_and_driver_status(self):
        observer = ReleaseCLI(methodName='runTest')
        observer.state = self.base / 'state'
        observer.state.mkdir()
        observer.db = self.db
        persisted = {'stage': 'checks', 'status': 'waiting', 'receipts': {'checks': {'next': 'plan'}}}
        (observer.state / 'run.json').write_text(json.dumps(persisted))
        process = mock.Mock(pid=123)
        for returncode in (3, None):
            with self.subTest(returncode=returncode):
                process.reset_mock()
                process.poll.return_value = returncode
                process.communicate.return_value = ('output', 'diagnostic')
                with mock.patch('time.monotonic', side_effect=[0, 0, observer.AWAIT_STAGE_TIMEOUT + 1]), \
                        mock.patch('time.sleep'):
                    with self.assertRaises(AssertionError) as failed:
                        observer.await_stage(process, 'publication')
                message = str(failed.exception)
                self.assertIn('returncode=' + repr(returncode), message)
                self.assertIn('persisted_state=' + json.dumps(persisted), message)
                self.assertIn('controller_marker=False', message)
                if returncode is None:
                    process.communicate.assert_not_called()
                    self.assertIn('driver still running', message)
                else:
                    self.assertIn('diagnostic', message)

    def test_fixture_writers_publish_complete_documents_atomically(self):
        original_file = tempfile.NamedTemporaryFile
        for writer in ('gate', 'gh', 'git-error', 'git-push', 'cargo', 'controller'):
            with self.subTest(writer=writer):
                old = fixture_data(self.db)
                expected = copy.deepcopy(old)
                if writer == 'gate':
                    expected['gate_runs'] = old.get('gate_runs', 0) + 1
                elif writer == 'gh':
                    expected.setdefault('api_requests', []).append('repos/o/r')
                elif writer == 'git-error':
                    expected['last_git_error'] = 'controlled git error'
                elif writer == 'git-push':
                    expected.setdefault('effects', []).append('push')
                elif writer == 'cargo':
                    expected.setdefault('effects', []).append('metadata')
                else:
                    expected['controlled'] = True
                observations = []

                @contextmanager
                def controlled_file(*args, **kwargs):
                    with original_file(*args, **kwargs) as stream:
                        self.assertEqual(Path(stream.name).parent, self.db.parent)
                        self.assertNotEqual(Path(stream.name), self.db)

                        def write(document):
                            # Observe actual partial bytes in the temporary file,
                            # then a complete document still awaiting publication.
                            split = len(document) // 2
                            stream.write(document[:split])
                            stream.flush()
                            self.assertEqual(Path(stream.name).read_text(), document[:split])
                            self.assertEqual(fixture_data(self.db), old)
                            observations.append('partial')
                            stream.write(document[split:])
                            stream.flush()
                            self.assertEqual(json.loads(Path(stream.name).read_text()), expected)
                            self.assertEqual(fixture_data(self.db), old)
                            observations.append('unpublished')

                        wrapped = mock.Mock(wraps=stream)
                        wrapped.name = stream.name
                        wrapped.write.side_effect = write
                        yield wrapped

                with mock.patch.dict(os.environ, self.env), \
                        mock.patch('tempfile.NamedTemporaryFile', controlled_file):
                    if writer == 'controller':
                        fixture_data(self.db, controlled=True)
                    else:
                        path = self.gate if writer == 'gate' else self.bin / writer.split('-')[0]
                        args = ['api', 'repos/o/r'] if writer == 'gh' else (
                            ['push'] if writer == 'git-push' else (
                                ['update', '--workspace', '--offline', '--quiet'] if writer == 'cargo' else []))

                        def child_stub(command, **kwargs):
                            # Intercept only the two explicit fixture delegation
                            # sites. Neither Git nor release-contract is executed.
                            if writer == 'gate':
                                self.assertEqual(command, [sys.executable, '-I', 'scripts/release-contract.py'])
                                self.assertEqual(kwargs, {'check': True})
                            else:
                                self.assertTrue(writer.startswith('git-'))
                                self.assertEqual(command, [self.env['REAL_GIT'], *args])
                                self.assertEqual(kwargs, {'capture_output': True})
                            return subprocess.CompletedProcess(command, 1 if writer == 'git-error' else 0,
                                                               b'', b'controlled git error' if writer == 'git-error' else b'')

                        with mock.patch.object(sys, 'argv', [str(path), *args]), \
                                mock.patch('subprocess.run', side_effect=child_stub) as child, \
                                mock.patch('sys.stdout'), mock.patch('sys.stderr'), \
                                self.assertRaises(SystemExit) as stopped:
                            runpy.run_path(str(path), run_name='__main__')
                        self.assertEqual(stopped.exception.code, 1 if writer == 'git-error' else 0)
                        self.assertEqual(child.call_count, 1 if writer in ('gate', 'git-error', 'git-push') else 0)
                self.assertEqual(observations, ['partial', 'unpublished'])
                self.assertEqual(fixture_data(self.db), expected)
                self.assertEqual(list(self.base.glob('github.json.*.tmp')), [])


class FixtureHandshake(unittest.TestCase):
    def test_barrier_requires_current_driver_generation_candidate_and_completed_response(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            db, state = root / 'github.json', root / 'run.json'
            publish_fixture_db(state, {'identity': 'exact-run', 'candidate': 'head',
                                       'stage': 'checks', 'status': 'waiting'})
            event = {'driver': 123, 'generation': 7, 'candidate': 'head', 'token': 'fresh',
                     'sequence': 20, 'kind': 'ci', 'checks': 'pending'}
            marker = Path(str(db) + '.barrier-123-checks-7')
            env = {'FIXTURE_RUN_STATE': str(state), 'FIXTURE_DRIVER_TOKEN': 'fresh'}
            args = ['show', 'source:scripts/release-observation.py']
            for changed in ({'driver': 456}, {'generation': 6}, {'candidate': 'foreign'},
                            {'token': 'old'}, {'kind': 'other'}, {'checks': 'complete'}):
                with self.subTest(changed=changed):
                    publish_fixture_db(db, {'barrier_stage': 'checks', 'control_generation': 7,
                                            'observations': [{**event, **changed}]})
                    with mock.patch.dict(os.environ, env), mock.patch('os.getppid', return_value=123):
                        fixture_barrier(db, args)
                    self.assertFalse(marker.exists())
            publish_fixture_db(db, {'barrier_stage': 'checks', 'control_generation': 7,
                                    'observations': [event]})
            Path(str(db) + '.controller-123').touch()
            with mock.patch.dict(os.environ, env), mock.patch('os.getppid', return_value=123):
                fixture_barrier(db, ['status'])
                self.assertFalse(marker.exists())
                def release(_):
                    self.assertEqual(json.loads(marker.read_text()),
                                     {'identity': 'exact-run', 'sequence': 20, 'token': 'fresh',
                                      'driver': 123, 'generation': 7, 'candidate': 'head'})
                    Path(str(marker) + '.release').touch()
                with mock.patch('time.sleep', side_effect=release):
                    fixture_barrier(db, args)
            self.assertEqual(json.loads(state.read_text())['status'], 'waiting')
            self.assertEqual(fixture_data(db)['observations'], [event])

    def test_validation_barrier_holds_only_prepublication_lookup_not_postmerge_fetch(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            db, state_path = root / 'github.json', root / 'run.json'
            receipt = {'status': 'complete', 'key': 'exact-check', 'commands': [{'exit': 0}]}
            state = {'identity': 'exact-run', 'candidate': 'head', 'stage': 'validation', 'status': 'complete',
                     'plan': {'branch': 'release/v1', 'repo': 'o/r'}, 'receipts': {'validation': receipt}}
            data = {'barrier_stage': 'validation', 'control_generation': 7,
                    'observation_sequence': 20, 'observations': [
                        {'driver': 123, 'generation': 7, 'candidate': 'head',
                         'token': 'fresh', 'sequence': 20, 'kind': 'pr', 'pr': 'MERGED'}]}
            args = ['pr', 'list', '--head', 'release/v1', '--state', 'all', '--json',
                    'number,url,state,isDraft,headRefOid,baseRefName,mergeCommit,isCrossRepository,labels',
                    '--repo', 'o/r']
            marker = Path(str(db) + '.barrier-123-validation-7')
            env = {'FIXTURE_RUN_STATE': str(state_path), 'FIXTURE_DRIVER_TOKEN': 'fresh'}
            with mock.patch.dict(os.environ, env), mock.patch('os.getppid', return_value=123):
                for changed in ({}, {'stage': 'publication', 'receipts': {
                        'validation': receipt, 'merge': {'status': 'complete'}}}):
                    publish_fixture_db(state_path, {**state, **changed})
                    publish_fixture_db(db, data)
                    fixture_barrier(db, ['fetch', 'origin'])
                    self.assertFalse(marker.exists())
                # A late PR lookup cannot substitute for the immediate boundary either.
                fixture_barrier(db, args, command='gh')
                self.assertFalse(marker.exists())
                for changed in ({'stage': 'checks'}, {'receipts': {'validation': {'status': 'intent'}}},
                                {'receipts': {'validation': receipt, 'branch': {'status': 'intent'}}}):
                    publish_fixture_db(state_path, {**state, **changed})
                    fixture_barrier(db, args, command='gh')
                    self.assertFalse(marker.exists())
                publish_fixture_db(state_path, state)
                # No fabricated PR response is needed to hold an unfinished lookup.
                publish_fixture_db(db, {**data, 'observations': []})
                def release(_):
                    observed = json.loads(marker.read_text())
                    self.assertEqual(observed, {
                        'identity': 'exact-run', 'candidate': 'head', 'driver': 123,
                        'generation': 7, 'token': 'fresh', 'sequence': 21,
                        'kind': 'held-request', 'command': ['gh', *args], 'validation': receipt})
                    # This transaction would deadlock if the wait still held the lock.
                    fixture_data(db, parent_acknowledged=True)
                    Path(str(marker) + '.release').touch()
                with mock.patch('time.sleep', side_effect=release):
                    fixture_barrier(db, args, command='gh')
                self.assertEqual(fixture_data(db)['observations'], [])
                self.assertEqual(json.loads(state_path.read_text()), state)

    def test_full_profile_barrier_distinguishes_delivered_fast_plan_and_missing_current_plan(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            db, state = root / 'github.json', root / 'run.json'
            publish_fixture_db(state, {'identity': 'exact-run', 'candidate': 'head',
                                       'stage': 'checks', 'status': 'waiting'})
            common = {'driver': 123, 'generation': 7, 'candidate': 'head',
                      'token': 'fresh', 'sequence': 20}
            fast = {**common, 'kind': 'plan', 'profile': 'fast', 'labels': [], 'run_id': 10}
            missing = {**common, 'kind': 'artifacts', 'missing': True, 'run_id': 20}
            marker = Path(str(db) + '.barrier-123-checks-7')
            for control, event, invalid in (
                    ('fast', fast, [missing, {**fast, 'profile': 'full'},
                                    {**fast, 'labels': ['release:full']}, {**fast, 'run_id': 20}]),
                    ('missing', missing, [fast, {**missing, 'run_id': 10},
                                         {**missing, 'missing': False}])):
                with self.subTest(control=control):
                    env = {'FIXTURE_RUN_STATE': str(state), 'FIXTURE_DRIVER_TOKEN': 'fresh'}
                    for stale in invalid:
                        publish_fixture_db(db, {'barrier_stage': 'checks', 'barrier_check': control,
                                                'control_generation': 7, 'observations': [stale]})
                        with mock.patch.dict(os.environ, env), mock.patch('os.getppid', return_value=123):
                            fixture_barrier(db, ['show', 'source:scripts/release-observation.py'])
                        self.assertFalse(marker.exists())
                    publish_fixture_db(db, {'barrier_stage': 'checks', 'barrier_check': control,
                                            'control_generation': 7, 'observations': [event]})
                    def release(_):
                        self.assertEqual(json.loads(marker.read_text())['sequence'], 20)
                        Path(str(marker) + '.release').touch()
                    with mock.patch.dict(os.environ, env), mock.patch('os.getppid', return_value=123), \
                            mock.patch('time.sleep', side_effect=release):
                        fixture_barrier(db, ['show', 'source:scripts/release-observation.py'])
                    self.assertTrue(marker.exists())
                    marker.unlink()
                    Path(str(marker) + '.release').unlink()

    def test_parent_rejects_stale_markers_and_uses_each_drivers_own_token(self):
        with tempfile.TemporaryDirectory() as name:
            case = ReleaseCLI()
            case.base = Path(name)
            case.db = case.base / 'github.json'
            case.state = case.base / 'state'
            case.state.mkdir()
            state = {'identity': 'exact-run', 'candidate': 'head',
                     'stage': 'checks', 'status': 'waiting'}
            publish_fixture_db(case.state / 'run.json', state)
            publish_fixture_db(case.db, {'control_generation': 7})
            # A later driver's start must not change the token accepted for this one.
            case.env = {'FIXTURE_DRIVER_TOKEN': 'later-driver'}
            process = mock.Mock(pid=123, driver_token='own-token', barrier_sequence=19)
            process.poll.return_value = None
            marker = case.barrier_path(process, 'checks', 7)
            current = {'identity': 'exact-run', 'candidate': 'head', 'driver': 123,
                       'generation': 7, 'token': 'own-token', 'sequence': 20}
            for changed in ({'identity': 'old-run'}, {'driver': 456}, {'generation': 6},
                            {'candidate': 'foreign'}, {'token': 'later-driver'}, {'sequence': 19}):
                with self.subTest(changed=changed):
                    process.barrier_sequence = 19
                    publish_fixture_db(marker, {**current, **changed})
                    def publish_current(_):
                        self.assertEqual(process.barrier_sequence, 19)
                        publish_fixture_db(marker, current)
                    with mock.patch('time.sleep', side_effect=publish_current) as wait:
                        self.assertEqual(case.await_stage(process, 'checks'), state)
                    wait.assert_called_once()
                    self.assertEqual(process.barrier_sequence, 20)

    def test_barrier_publication_is_whole_or_absent_even_when_interrupted(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            db, state = root / 'github.json', root / 'run.json'
            publish_fixture_db(state, {'identity': 'exact-run', 'candidate': 'head',
                                       'stage': 'checks', 'status': 'waiting'})
            event = {'driver': 123, 'generation': 7, 'candidate': 'head', 'token': 'fresh',
                     'sequence': 20, 'kind': 'ci', 'checks': 'pending'}
            publish_fixture_db(db, {'barrier_stage': 'checks', 'control_generation': 7,
                                    'observations': [event]})
            marker = Path(str(db) + '.barrier-123-checks-7')
            expected = {'identity': 'exact-run', 'sequence': 20, 'token': 'fresh',
                        'driver': 123, 'generation': 7, 'candidate': 'head'}
            original = tempfile.NamedTemporaryFile
            for interrupted in (True, False):
                with self.subTest(interrupted=interrupted):
                    @contextmanager
                    def partial_file(*args, **kwargs):
                        with original(*args, **kwargs) as stream:
                            def write(document):
                                split = len(document) // 2
                                stream.write(document[:split])
                                stream.flush()
                                self.assertFalse(marker.exists())
                                self.assertEqual(Path(stream.name).read_text(), document[:split])
                                if interrupted:
                                    raise InterruptedError('controlled partial marker interruption')
                                stream.write(document[split:])
                                stream.flush()
                                self.assertFalse(marker.exists())
                                self.assertEqual(json.loads(Path(stream.name).read_text()), expected)
                            wrapped = mock.Mock(wraps=stream)
                            wrapped.name = stream.name
                            wrapped.write.side_effect = write
                            yield wrapped
                    def release(_):
                        self.assertEqual(json.loads(marker.read_text()), expected)
                        Path(str(marker) + '.release').touch()
                    with mock.patch.dict(os.environ, {'FIXTURE_RUN_STATE': str(state),
                                                       'FIXTURE_DRIVER_TOKEN': 'fresh'}), \
                            mock.patch('os.getppid', return_value=123), \
                            mock.patch('tempfile.NamedTemporaryFile', partial_file), \
                            mock.patch('time.sleep', side_effect=release):
                        if interrupted:
                            with self.assertRaises(InterruptedError):
                                fixture_barrier(db, ['show', 'source:scripts/release-observation.py'])
                            self.assertFalse(marker.exists())
                        else:
                            fixture_barrier(db, ['show', 'source:scripts/release-observation.py'])
                            self.assertEqual(json.loads(marker.read_text()), expected)
                    self.assertEqual(list(root.glob(marker.name + '.*.tmp')), [])

    def test_driver_wait_and_each_drain_share_one_deadline(self):
        process = FixtureDriver.__new__(FixtureDriver)
        process.process = mock.Mock(args=['owned-driver'], returncode=7)
        process.threads = [mock.Mock(), mock.Mock()]
        process.threads[0].is_alive.return_value = False
        process.threads[1].is_alive.return_value = True
        process.tails = ['captured stdout', 'captured stderr']
        with mock.patch('time.monotonic', side_effect=[10, 11, 13, 15]), \
                self.assertRaises(subprocess.TimeoutExpired) as caught:
            process.communicate(timeout=5)
        process.process.wait.assert_called_once_with(timeout=4)
        process.threads[0].join.assert_called_once_with(timeout=2)
        process.threads[1].join.assert_called_once_with(timeout=0)
        self.assertEqual(caught.exception.timeout, 5)
        self.assertEqual(caught.exception.output, 'captured stdout')
        self.assertEqual(caught.exception.stderr, 'captured stderr')
        self.assertEqual(process.returncode, 7)

    def test_driver_deadline_includes_both_retained_pipes_and_preserves_output(self):
        for retained in ('stdout', 'stderr'):
            with self.subTest(retained=retained):
                read_out, write_out = os.pipe()
                read_err, write_err = os.pipe()
                holder = subprocess.Popen(
                    [sys.executable, '-c', 'import sys;sys.stdin.read();print("holder-tail", flush=True)'],
                    stdin=subprocess.PIPE, stdout=write_out if retained == 'stdout' else write_err,
                    stderr=subprocess.DEVNULL, text=True)
                leader = subprocess.Popen(
                    [sys.executable, '-c', 'import sys;print("leader-out", flush=True);'
                     'print("leader-err", file=sys.stderr, flush=True);sys.exit(7)'],
                    stdout=write_out, stderr=write_err)
                os.close(write_out)
                os.close(write_err)
                leader.stdout = os.fdopen(read_out, 'r')
                leader.stderr = os.fdopen(read_err, 'r')
                process = FixtureDriver(leader)
                try:
                    leader.wait(timeout=5)
                    started = time.monotonic()
                    with self.assertRaises(subprocess.TimeoutExpired) as caught:
                        process.communicate(timeout=.5)
                    self.assertLess(time.monotonic() - started, 2)
                    self.assertEqual(process.returncode, 7)
                    self.assertIn('leader-out', caught.exception.output)
                    self.assertIn('leader-err', caught.exception.stderr)
                    self.assertTrue(any(t.is_alive() for t in process.threads))
                finally:
                    holder.communicate(timeout=5)
                    if leader.poll() is None:
                        leader.kill()
                    out, err = process.communicate(timeout=5)
                self.assertEqual(process.returncode, 7)
                self.assertIn('leader-out', out)
                self.assertIn('leader-err', err)
                self.assertIn('holder-tail', out if retained == 'stdout' else err)
                self.assertFalse(any(t.is_alive() for t in process.threads))

    def test_bounded_diagnostics_preserve_exit_and_actual_state_or_absence(self):
        with tempfile.TemporaryDirectory() as name:
            case = ReleaseCLI()
            case.base = Path(name)
            case.state = case.base / 'state'
            case.state.mkdir()
            case.db = case.base / 'github.json'
            publish_fixture_db(case.db, {'effects': ['merge'],
                                        'observations': [{'sequence': 9, 'kind': 'signing',
                                                          'token': 'private-correlation', 'driver': 987}]})
            process = mock.Mock()
            process.poll.return_value = 124
            process.truncated = [True, False]
            process.tails = [str(case.base) + 'x' * 10000, 'driver timed out']
            missing = json.loads(case.driver_diagnostics(process, 'checks'))
            self.assertEqual(missing['state'], 'missing or malformed')
            self.assertEqual(missing['returncode'], 124)
            for malformed in ('null', '[]', '{broken'):
                (case.state / 'run.json').write_text(malformed)
                self.assertEqual(json.loads(case.driver_diagnostics(process, 'checks'))['state'],
                                 'missing or malformed')
            (case.state / 'run.json').write_text(json.dumps({
                'stage': 'publication', 'status': 'intent',
                'receipts': {'publication': {'next': 'waiting for signed readback'}}}))
            diagnostic = case.driver_diagnostics(process, 'ready')
            self.assertLess(len(diagnostic), 8192)
            self.assertNotIn(str(case.base), diagnostic)
            self.assertNotIn('private-correlation', diagnostic)
            self.assertNotIn('987', diagnostic)
            value = json.loads(diagnostic)
            self.assertEqual((value['stage'], value['status'], value['returncode']),
                             ('publication', 'intent', 124))
            self.assertEqual(value['next'], 'waiting for signed readback')
            self.assertTrue(value['output_truncated'][0])

    def test_split_utf8_on_both_real_pipes_preserves_json_and_timeout_diagnostics(self):
        from types import SimpleNamespace

        document = json.dumps({'result': '€雪🙂'}, ensure_ascii=False) + '\n'
        diagnostic = 'stderr: €雪🙂\n'
        for timeout_capture in (False, True):
            with self.subTest(timeout_capture=timeout_capture):
                child = subprocess.Popen(
                    [sys.executable, '-c',
                     'import os,sys;os.write(1,sys.argv[1].encode());'
                     'os.write(2,sys.argv[2].encode());sys.stdin.read()', document, diagnostic],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                # Force every multibyte character across real pipe reads, independently
                # of how the kernel batches the writes or schedules either drain.
                for name in ('stdout', 'stderr'):
                    stream = getattr(child, name)
                    buffer = SimpleNamespace(read1=lambda _, stream=stream: stream.buffer.read1(1))
                    setattr(child, name, SimpleNamespace(buffer=buffer, close=stream.close))
                process = FixtureDriver(child)
                try:
                    deadline = time.monotonic() + 5
                    while process.tails != [document, diagnostic] and time.monotonic() < deadline:
                        time.sleep(.01)
                    self.assertEqual(process.tails, [document, diagnostic])
                    if timeout_capture:
                        with self.assertRaises(subprocess.TimeoutExpired) as caught:
                            process.communicate(timeout=.1)
                        self.assertEqual(caught.exception.output, document)
                        self.assertEqual(caught.exception.stderr, diagnostic)
                        self.assertIsNone(process.returncode)
                    child.stdin.close()
                    out, err = process.communicate(timeout=5)
                    self.assertEqual(out, document)
                    self.assertEqual(json.loads(out), {'result': '€雪🙂'})
                    self.assertEqual(err, diagnostic)
                    self.assertEqual(process.truncated, [False, False])
                    self.assertEqual(process.returncode, 0)
                finally:
                    if process.poll() is None:
                        process.kill()
                    process.communicate(timeout=5)
                    child.stdin.close()

    def test_utf8_decoder_flushes_incomplete_character_once_at_eof_on_each_pipe(self):
        process = FixtureDriver(subprocess.Popen(
            [sys.executable, '-c',
             r"import os;os.write(1,b'out:\xe2\x82');os.write(2,b'err:\xf0\x9f')"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True))
        try:
            self.assertEqual(process.communicate(timeout=5), ('out:�', 'err:�'))
            self.assertEqual(process.returncode, 0)
            self.assertEqual(process.truncated, [False, False])
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=5)

    def test_cleanup_releases_real_retained_pipe_child_publishing_after_enumeration(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            db, state = root / 'github.json', root / 'run.json'
            ready, release, finished = root / 'ready', root / 'release', root / 'finished'
            publish_fixture_db(state, {'identity': 'exact-run', 'candidate': 'head',
                                       'stage': 'checks', 'status': 'waiting'})
            # The child suspends immediately before atomic marker publication.
            # Its parent owns the driver pipes; cleanup kills that parent before
            # the test allows publication, reproducing the enumeration race.
            child_code = FIXTURE_DB_HELPER + r"""
import sys
path, state, ready, release, finished = map(Path, sys.argv[1:])
os.environ.update(FIXTURE_RUN_STATE=str(state), FIXTURE_DRIVER_TOKEN='owned')
publish_fixture_db(path, {'barrier_stage':'checks', 'control_generation':7,
    'observations':[{'driver':os.getppid(), 'generation':7, 'candidate':'head',
        'token':'owned', 'sequence':20, 'kind':'ci', 'checks':'pending'}]})
original = publish_fixture_db
def held_publication(path, value):
    ready.write_text(str(os.getpid()))
    while not release.exists():
        time.sleep(.01)
    original(path, value)
publish_fixture_db = held_publication
print('owned child before late marker', flush=True)
fixture_barrier(path, ['show', 'source:scripts/release-observation.py'])
finished.touch()
print('owned child exited barrier', file=sys.stderr, flush=True)
"""
            # Imports are outside the copied function bodies in this real child.
            child_code = 'import os,time\nfrom pathlib import Path\n' + child_code
            leader_code = ('import subprocess,sys;'
                           'subprocess.Popen([sys.executable,"-c",sys.argv[1],*sys.argv[2:]]);'
                           'sys.stdin.read()')
            leader = subprocess.Popen(
                [sys.executable, '-c', leader_code, child_code,
                 *map(str, (db, state, ready, release, finished))], stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            process = FixtureDriver(leader)
            completed = threading.Event()
            errors = []
            def cleanup():
                try:
                    cleanup_fixture_driver(process, db)
                except BaseException as error:
                    errors.append(error)
                finally:
                    completed.set()
            cleanup_thread = threading.Thread(target=cleanup, daemon=True)
            try:
                deadline = time.monotonic() + 5
                while not ready.exists() and time.monotonic() < deadline:
                    time.sleep(.01)
                self.assertTrue(ready.exists(), process.tails)
                self.assertEqual(list(root.glob('github.json.barrier-*')), [])
                started = time.monotonic()
                cleanup_thread.start()
                leader.wait(timeout=5)
                # No marker existed when cleanup enumerated. Only now publish it.
                release.touch()
                self.assertTrue(completed.wait(5), process.tails)
                self.assertLess(time.monotonic() - started, 5)
                self.assertEqual(errors, [])
                self.assertEqual(process.returncode, -signal.SIGKILL)
                self.assertTrue(finished.exists(), process.tails)
                self.assertFalse(any(t.is_alive() for t in process.threads))
                child_status = subprocess.run(['ps', '-p', ready.read_text(), '-o', 'stat='],
                                              capture_output=True, text=True, timeout=5)
                self.assertIn(child_status.returncode, (0, 1), child_status.stderr)
                self.assertTrue(not child_status.stdout.strip()
                                or child_status.stdout.strip().startswith('Z'), child_status.stdout)
                self.assertIn('owned child before late marker', process.tails[0])
                self.assertIn('owned child exited barrier', process.tails[1])
                marker = next(root.glob('github.json.barrier-*'))
                self.assertFalse(Path(str(marker) + '.release').exists())
                self.assertEqual(json.loads(marker.read_text())['driver'], leader.pid)
                case = ReleaseCLI()
                case.base, case.db, case.state = root, db, root
                diagnostics = json.loads(case.driver_diagnostics(process, 'checks'))
                self.assertEqual(diagnostics['returncode'], -signal.SIGKILL)
                self.assertEqual((diagnostics['stage'], diagnostics['status']), ('checks', 'waiting'))
                self.assertIn('owned child before late marker', diagnostics['output_tails'][0])
                self.assertIn('owned child exited barrier', diagnostics['output_tails'][1])
                # EOF on both inherited pipes plus the child's final marker proves
                # the owned child completed; no process-wide signals are used.
            finally:
                release.touch()
                if process.poll() is None:
                    process.kill()
                process.communicate(timeout=5)
                leader.stdin.close()
                if cleanup_thread.ident is not None:
                    cleanup_thread.join(timeout=5)

    def test_driver_capture_drains_large_output_without_losing_exit_status(self):
        process = FixtureDriver(subprocess.Popen(
            [sys.executable, '-c', 'import sys;sys.stdout.write("x"*300000);'
             'sys.stderr.write("y"*300000);sys.exit(7)'],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True))
        try:
            out, err = process.communicate(timeout=5)
            self.assertEqual(process.returncode, 7)
            self.assertEqual(len(out), 262144)
            self.assertEqual(len(err), 262144)
            self.assertEqual(process.truncated, [True, True])
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=5)


class FixtureConcurrency(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name)
        self.db = self.base / 'github.json'
        publish_fixture_db(self.db, {'checks': 'pending', 'jobs': [], 'unrelated': 42})
        self.bin = self.base / 'bin'
        write_fixture_executables(self.bin)
        self.env = {**os.environ, 'FAKE_DB': str(self.db), 'REAL_GIT': GIT}

    def child(self, command, **env):
        process = subprocess.Popen(command, env={**self.env, **env},
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        def cleanup():
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=20)
        self.addCleanup(cleanup)
        return process

    def wait_marker(self, marker, process):
        deadline = time.monotonic() + 5
        while not marker.exists():
            self.assertIsNone(process.poll(), 'child exited before transaction marker')
            self.assertLess(time.monotonic(), deadline, 'missing transaction marker')
            time.sleep(.01)

    def test_locked_read_serializes_actual_gh_and_parent_acknowledgement(self):
        import fcntl
        for parent_first in (False, True):
            with self.subTest(parent_first=parent_first):
                publish_fixture_db(self.db, {'checks': 'pending', 'jobs': [], 'unrelated': 42})
                success = [{'name': 'sign and publish', 'conclusion': 'success'}]
                if parent_first:
                    fixture_data(self.db, checks='pass', jobs=success)
                marker = self.base / ('read-' + str(parent_first))
                child = self.child([str(self.bin / 'gh'), 'api', 'repos/o/r'],
                                   FIXTURE_TRANSACTION_READY=str(marker))
                self.wait_marker(marker, child)
                with Path(str(self.db) + '.lock').open('a') as lock:
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                updater = None
                if not parent_first:
                    attempted = self.base / 'updater-started'
                    code = (FIXTURE_DB_HELPER + '\nfrom pathlib import Path\n'
                            + 'Path(' + repr(str(attempted)) + ').touch()\n'
                            + 'with fixture_transaction(' + repr(str(self.db)) + ') as d:\n'
                            + ' d.update(checks="pass",jobs=' + repr(success) + ')\n'
                            + ' publish_fixture_db(' + repr(str(self.db)) + ',d)\n')
                    updater = self.child([sys.executable, '-c', code])
                    self.wait_marker(attempted, updater)
                Path(str(marker) + '.release').touch()
                out, err = child.communicate(timeout=5)
                self.assertEqual(child.returncode, 0, err)
                self.assertEqual(json.loads(out)['full_name'], 'o/r')
                if updater:
                    _, err = updater.communicate(timeout=5)
                    self.assertEqual(updater.returncode, 0, err)
                data = fixture_data(self.db)
                self.assertEqual(data['checks'], 'pass')
                self.assertEqual(data['jobs'], success)
                self.assertEqual(data['api_requests'], ['repos/o/r'])
                self.assertEqual(data['unrelated'], 42)

    def test_competing_counters_effects_and_failure_release_the_transaction(self):
        gate = self.base / 'verify.sh'
        write_fixture_gate(gate)
        gate.write_text(gate.read_text().replace(
            'subprocess.run([sys.executable,"-I","scripts/release-contract.py"],check=True)',
            'None'))
        processes = [self.child([str(self.bin / 'cargo'), 'update', '--workspace', '--offline', '--quiet'])
                     for _ in range(3)] + [self.child([str(gate)]) for _ in range(3)]
        fixture_data(self.db, checks='pass')
        for process in processes:
            _, err = process.communicate(timeout=5)
            self.assertEqual(process.returncode, 0, err)
        data = fixture_data(self.db)
        self.assertEqual(data['effects'], ['metadata'] * 3)
        self.assertEqual(data['gate_runs'], 3)
        self.assertEqual(data['checks'], 'pass')
        self.assertEqual(data['unrelated'], 42)
        fixture_data(self.db, crash='metadata:before')
        child = self.child([str(self.bin / 'cargo'), 'update', '--workspace', '--offline', '--quiet'])
        child.communicate(timeout=5)
        self.assertEqual(child.returncode, 55)
        fixture_data(self.db, checks='pending')
        self.assertEqual(fixture_data(self.db)['effects'], ['metadata'] * 3)
        before = fixture_data(self.db)
        with self.assertRaisesRegex(OSError, 'controlled failure'), \
                mock.patch('os.replace', side_effect=OSError('controlled failure')):
            fixture_data(self.db, checks='pass')
        self.assertEqual(fixture_data(self.db), before)
        self.assertEqual(list(self.base.glob('github.json.*.tmp')), [])
        fixture_data(self.db, checks='pass')
        self.assertEqual(fixture_data(self.db)['checks'], 'pass')


class FixtureDriver:
    """Drain both pipes continuously, retaining bounded tails and the final JSON."""

    def __init__(self, process):
        self.process = process
        self.tails = ['', '']
        self.truncated = [False, False]
        self.threads = []
        self.barrier_sequence = 0
        for index, stream in enumerate((process.stdout, process.stderr)):
            def drain(index=index, stream=stream):
                decoder = codecs.getincrementaldecoder('utf-8')(errors='replace')
                while True:
                    raw = stream.buffer.read1(4096)
                    chunk = decoder.decode(raw, final=not raw)
                    value = self.tails[index] + chunk
                    self.truncated[index] |= len(value) > 262144
                    self.tails[index] = value[-262144:]
                    if not raw:
                        break
                stream.close()
            thread = threading.Thread(target=drain, daemon=True)
            thread.start()
            self.threads.append(thread)

    def __getattr__(self, name):
        return getattr(self.process, name)

    def communicate(self, timeout=None):
        deadline = None if timeout is None else time.monotonic() + timeout

        def remaining():
            return None if deadline is None else max(0, deadline - time.monotonic())

        try:
            self.process.wait(timeout=remaining())
            for thread in self.threads:
                thread.join(timeout=remaining())
                if thread.is_alive():
                    raise subprocess.TimeoutExpired(self.process.args, timeout)
        except subprocess.TimeoutExpired:
            raise subprocess.TimeoutExpired(self.process.args, timeout,
                                            output=self.tails[0], stderr=self.tails[1]) from None
        return tuple(self.tails)


def cleanup_fixture_driver(process, db):
    for marker in db.parent.glob(db.name + '.barrier-' + str(process.pid) + '-*'):
        if not marker.name.endswith('.release'):
            Path(str(marker) + '.release').touch()
    if process.poll() is None:
        process.kill()
    process.communicate(timeout=20)


_TEMPLATE_CACHE = {}


def _cleanup_template_cache():
    for entry in _TEMPLATE_CACHE.values():
        entry['tmp'].cleanup()
    _TEMPLATE_CACHE.clear()


atexit.register(_cleanup_template_cache)


def fixture_archive(version, target):
    return f'af-v{version}-{target}.tar.gz'


def _minisign_ed25519_flags(binary=None):
    exe = binary or MINISIGN or 'minisign'
    result = subprocess.run([exe, '-v'], capture_output=True, text=True, timeout=10)
    match = re.search(r'minisign\s+(\d+)\.', result.stdout + result.stderr)
    return ['-E'] if match and int(match.group(1)) >= 2 else []


def sign_fixture_sums(secret_key, sums, version):
    subprocess.run([MINISIGN, '-S', '-q',
                    '-s', str(secret_key), '-m', str(sums),
                    '-x', f'{sums}.minisig', '-t', f'af v{version}'], check=True, capture_output=True)


def write_fixture_pin(source, targets, secret_key, version, publication=None):
    directory = source / f'.af/release-checksums/v{version}'
    sums = directory / 'SHA256SUMS'
    signature = directory / 'SHA256SUMS.minisig'
    if not directory.exists():
        directory.mkdir(parents=True)
        if publication is None:
            names = [fixture_archive(version, target) for target in targets]
            sums.write_text(''.join(f'{hashlib.sha256(name.encode()).hexdigest()}  {name}\n'
                                    for name in names))
            sign_fixture_sums(secret_key, sums, version)
        else:
            shutil.copyfile(publication / sums.name, sums)
            shutil.copyfile(publication / signature.name, signature)
    digests = {name: digest for digest, name in
               (line.split('  ') for line in sums.read_text().splitlines())}
    (source / '.af/af.lock').write_text(
        f'[af]\nversion = "{version}"\n\n[af.digests]\n' + ''.join(
            f'{target} = "sha256:{digests[fixture_archive(version, target)]}"\n'
            for target in targets))


def _release_cli_template(root):
    key = Path(root).resolve()
    cached = _TEMPLATE_CACHE.get(key)
    if cached is not None:
        return cached
    tmp = tempfile.TemporaryDirectory()
    base = Path(tmp.name)
    source = base / 'source'
    source.mkdir()
    remote = base / 'remote.git'
    bin_dir = base / 'bin'
    fast_bin_dir = base / 'fastbin'
    write_fixture_executables(bin_dir)
    write_fast_fixture_shims(fast_bin_dir)
    env = {**os.environ,
           'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1',
           'GIT_CONFIG_COUNT': '2',
           'GIT_CONFIG_KEY_0': 'maintenance.autoDetach', 'GIT_CONFIG_VALUE_0': 'false',
           'GIT_CONFIG_KEY_1': 'gc.autoDetach', 'GIT_CONFIG_VALUE_1': 'false'}
    for name in ('dev', 'scripts/dev-release.py', 'scripts/attempt-ledger.py',
                 'scripts/release-contract.py',
                 'scripts/release-contract.json', 'scripts/release-observation.py',
                 'scripts/release_policy.py', 'scripts/devrec_records.py', 'scripts/af-pin.py',
                 '.github/workflows/release.yml', 'scripts/changelog-notes.py',
                 'CHANGELOG.md', 'rust-toolchain.toml', '.github/workflows/ci.yml',
                 '.github/workflows/validate.yml', 'scripts/test-classes.py',
                 '.config/test-quarantine.json'):
        target = source / name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(key / name, target)
    for name in ('schemas', 'scripts/performance/perflab', 'scripts/vendor/devrec', '.config/devrec'):
        # Copy bytes, not the sealed source's read-only file modes: these
        # disposable fixture schemas are intentionally mutated below.
        shutil.copytree(key / name, source / name, copy_function=shutil.copyfile)
    shutil.copyfile(key / 'scripts/telemetry-overhead.py', source / 'scripts/telemetry-overhead.py')
    for fixture in (key / 'fixtures').glob('telemetry-bench'):
        shutil.copytree(fixture, source / 'fixtures' / fixture.name)
    # copytree preserves directory modes even with copyfile. Only this
    # disposable copy may be made writable/searchable for fixture mutations.
    for directory in (source, *source.rglob('*')):
        if directory.is_dir():
            directory.chmod(directory.stat().st_mode | stat.S_IRWXU)
    policy = reviewed_policy(key)
    for name in policy['required_features']:
        path = source / name
        if not path.exists():
            path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(key / name, path)
    (source / 'changelog.d').mkdir()
    (source / 'changelog.d/README.md').write_text('Fragment instructions.\n')
    (source / 'changelog.d/note.md').write_text('- A reviewed feature.\n')
    (source / 'Cargo.toml').write_text(
        '[workspace]\nexclude = ["scripts/vendor/devrec"]\n[workspace.package]\nversion = "0.15.1-rc.3"\n')
    declaration_path = source / 'scripts/release-contract.json'
    prior = json.loads(declaration_path.read_text())
    declaration = {'schema': 'af.dev-release-contract/2', 'version': '0.15.1-rc.3',
                   'source': prior['source'], 'capabilities': prior['capabilities']}
    declaration_path.write_text(json.dumps(declaration))
    targets = sorted(policy['targets'])
    archive_note = f"<!-- af-release-targets:v1 {' '.join(targets)} -->"
    secret_key = base / 'release.key'
    public_key = source / 'crates/af/keys/release.pub'
    public_key.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run([MINISIGN, '-G', '-W', *_minisign_ed25519_flags(MINISIGN),
                    '-s', str(secret_key), '-p', str(public_key)],
                   check=True, capture_output=True)
    (source / 'CHANGELOG.md').write_text(
        '# Changelog\n\n## [Unreleased]\n\n'
        f'## [0.15.1-rc.3] - today\n\n{archive_note}\n\n'
        f'## [0.15.1-rc.2] - today\n\n{archive_note}\n')
    write_fixture_pin(source, targets, secret_key, '0.15.1-rc.2')
    write_fixture_pin(source, targets, secret_key, '0.15.1-rc.3')
    (source / 'Cargo.lock').write_text('# fixture lock\n')
    harness = source / 'scripts/performance/cli.py'
    harness.write_text(FIXTURE_DB_HELPER +
                       'import json,os,pathlib,sys\np=pathlib.Path("fixtures/performance/kernel-measure/pin")\n'
                       'if "--prepare-release" in sys.argv:\n p.parent.mkdir(parents=True,exist_ok=True);p.write_text("pin")\n'
                       'elif sys.argv[1:] == ["harness-digest","--preflight"]: sys.exit(0)\n'
                       'elif sys.argv[1:] == ["harness-digest","--check"]:\n'
                       ' if p.exists():\n'
                       '  f=os.environ["FAKE_DB"]\n'
                       '  with fixture_transaction(f) as d:\n'
                       '   d["metadata_check_runs"]=d.get("metadata_check_runs",0)+1;publish_fixture_db(f,d)\n'
                       '  sys.exit(9 if d.get("metadata_check_fail") else 0)\n'
                       'else: sys.exit(98)\n')
    write_fixture_gate(source / 'scripts/verify.sh')
    subprocess.check_output([GIT, 'init', '-q', '-b', 'main', str(source)],
                            text=True, stderr=subprocess.DEVNULL, env=env)
    subprocess.check_output([GIT, '-C', str(source), 'config', 'maintenance.auto', 'false'],
                            text=True, stderr=subprocess.DEVNULL, env=env)
    subprocess.check_output([GIT, '-C', str(source), 'add', '-A'],
                            text=True, stderr=subprocess.DEVNULL, env=env)
    subprocess.check_output([GIT, '-C', str(source), '-c', 'user.name=Test',
                             '-c', 'user.email=test@example.invalid', 'commit', '-qm', 'initial'],
                            text=True, stderr=subprocess.DEVNULL, env=env)
    subprocess.check_output([GIT, '-C', str(source), 'repack', '-a', '-d', '-q'],
                            text=True, stderr=subprocess.DEVNULL, env=env)
    subprocess.check_output([GIT, '-C', str(source), 'pack-refs', '--all'],
                            text=True, stderr=subprocess.DEVNULL, env=env)
    subprocess.check_output([GIT, 'clone', '--bare', '--no-local', str(source), str(remote)],
                            text=True, stderr=subprocess.DEVNULL, env=env)
    initial = subprocess.check_output([GIT, '-C', str(source), 'rev-parse', 'HEAD'],
                                      text=True, stderr=subprocess.DEVNULL, env=env).strip()
    cached = {'tmp': tmp, 'source': source, 'remote': remote, 'bin': bin_dir,
              'fastbin': fast_bin_dir, 'initial': initial,
              'targets': targets, 'archive_note': archive_note, 'secret_key': secret_key}
    _TEMPLATE_CACHE[key] = cached
    return cached


class ReleaseCLI(unittest.TestCase):
    AWAIT_STAGE_TIMEOUT = 90
    DRIVER_COMMUNICATE_TIMEOUT = 60

    def setUp(self):
        template = _release_cli_template(ROOT)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name)
        self.source = self.base / 'source'
        self.remote = self.base / 'remote.git'
        self.state = self.base / 'state'
        self.db = self.base / 'github.json'
        self.bin = self.base / 'bin'
        shutil.copytree(template['source'], self.source)
        shutil.copytree(template['remote'], self.remote)
        shutil.copytree(template['bin'], self.bin)
        self.initial = template['initial']
        self.targets = list(template['targets'])
        self.archive_note = template['archive_note']
        self.secret_key = self.base / 'release.key'
        shutil.copy2(template['secret_key'], self.secret_key)
        publish_fixture_db(self.db, {'remote': str(self.remote), 'source': str(self.source)})
        (self.base / 'tmp').mkdir()
        self.env = {**os.environ,
                    'PATH': str(template['fastbin']) + os.pathsep + str(self.bin) + os.pathsep + os.environ['PATH'],
                    'FAKE_PY_BIN': str(self.bin),
                    'FAKE_DB': str(self.db), 'REAL_GIT': GIT, 'REAL_MINISIGN': MINISIGN,
                    # DevRec builds with the real pinned tools. Shell shims serve release probes.
                    'CARGO': shutil.which(os.environ.get('CARGO', 'cargo')),
                    'RUSTC': os.environ.get('RUSTC') or shutil.which('rustc'),
                    'AF_DEVREC_TARGET_DIR': (os.environ.get('AF_DEVREC_TARGET_DIR') or os.environ.get('CARGO_TARGET_DIR')
                                             or os.environ.get('AF_CHECK_SCRATCH') or str(DEFAULT_DEVREC_TARGET)),
                    'CARGO_HOME': os.environ.get('CARGO_HOME', str(Path.home() / '.cargo')),
                    'RUSTUP_HOME': os.environ.get('RUSTUP_HOME', str(Path.home() / '.rustup')),
                    'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1',
                    # Automatic maintenance must finish inside each real Git command. Apple
                    # Git's detached maintenance can otherwise recreate metadata during teardown.
                    'GIT_CONFIG_COUNT': '2',
                    'GIT_CONFIG_KEY_0': 'maintenance.autoDetach', 'GIT_CONFIG_VALUE_0': 'false',
                    'GIT_CONFIG_KEY_1': 'gc.autoDetach', 'GIT_CONFIG_VALUE_1': 'false',
                    'HOME': str(self.base / 'home'), 'TMPDIR': str(self.base / 'tmp')}

    def git(self, *args):
        return subprocess.check_output([GIT, *map(str, args)], text=True, stderr=subprocess.DEVNULL, env=self.env).strip()

    def commit(self, title):
        self.git('-C', self.source, 'add', '-A')
        self.git('-C', self.source, '-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
                 'commit', '-qm', title)

    def data(self, **changes):
        return fixture_data(self.db, **changes)

    def cli(self, command, *args, ok=True, extra_env=None, drive=False, push_fault=None):
        if push_fault:
            entry = ['-c', inspect.getsource(run_with_push_fault) + '\nrun_with_push_fault()',
                     push_fault, str(self.state / 'run.json')]
        else:
            entry = [str(self.source / 'dev'), 'release']
        result = subprocess.run([sys.executable, *entry, command,
                                 '--repo', 'o/r', '--remote', str(self.remote), '--state', str(self.state),
                                 '--format', 'json', *([] if drive or command not in ('rc', 'resume') else ['--step']), *args], cwd=self.source,
                                env={**self.env, **(extra_env or {})}, text=True, capture_output=True)
        if ok:
            self.assertEqual(result.returncode, 0, result.stderr + self.data().get('last_git_error',''))
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout)
        return result

    def state_value(self):
        return json.loads((self.state / 'run.json').read_text())

    def start_driver(self, command='rc', timeout=None, profile=None):
        self.env['FIXTURE_RUN_STATE'] = str(self.state / 'run.json')
        token = secrets.token_hex(16)
        self.env['FIXTURE_DRIVER_TOKEN'] = token
        sequence = self.data().get('observation_sequence', 0)
        process = subprocess.Popen([sys.executable, str(self.source / 'dev'), 'release', command,
                    '--repo', 'o/r', '--remote', str(self.remote), '--state', str(self.state),
                    '--format', 'json', '--poll-interval', '1',
                    # Only deliberate timeout tests replace the CLI's normal driver deadline.
                    # Successful lifecycles remain bounded by await_stage, communicate and cleanup.
                    *([] if timeout is None else ['--timeout', str(timeout)]),
                    *(['--profile', profile] if profile else [])],
                    cwd=self.source, env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                    text=True)
        process = FixtureDriver(process)
        process.driver_token = token
        process.barrier_sequence = sequence
        self.addCleanup(cleanup_fixture_driver, process, self.db)
        return process

    def driver_diagnostics(self, process, requested):
        result = {'requested': requested, 'returncode': process.poll(),
                  'output_truncated': process.truncated}
        try:
            state = self.state_value()
            result.update(stage=state.get('stage'), status=state.get('status'),
                          next=state.get('receipts', {}).get(state.get('stage'), {}).get('next'))
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            result['state'] = 'missing or malformed'
        try:
            data = self.data()
            result['controls'] = {k: data.get(k) for k in ('checks', 'control_generation')}
            result['effects'] = {k: data.get('effects', []).count(k)
                                 for k in ('pr', 'merge', 'download')}
            result['observation'] = [
                {k: event.get(k) for k in ('sequence', 'generation', 'kind', 'checks',
                                           'pr', 'signing', 'assets')}
                for event in data.get('observations', [])[-1:]]
        except (OSError, ValueError, TypeError, AttributeError):
            result['controls'] = 'unreadable'
        result['output_tails'] = [tail[-1024:] for tail in process.tails]
        return json.dumps(result, default=str).replace(str(self.base), '<fixture>')[:8192]

    def barrier_path(self, process, stage, generation):
        return Path(str(self.db) + '.barrier-' + str(process.pid) + '-' + stage + '-' + str(generation))

    def await_stage(self, process, stage):
        deadline = time.monotonic() + self.AWAIT_STAGE_TIMEOUT
        while time.monotonic() < deadline:
            if process.poll() is not None:
                self.driver_failure(process, 'driver exited before waiting ' + stage,
                                    deadline=deadline)
            if (self.state / 'run.json').exists():
                state = self.state_value()
                waiting = state['stage'] == stage and state['status'] == 'waiting'
                validation = (stage == 'validation' and state['stage'] == stage
                              and state['status'] == 'complete' and
                              state.get('receipts', {}).get('validation', {}).get('status') == 'complete')
                if waiting or validation:
                    generation = self.data()['control_generation']
                    marker = self.barrier_path(process, stage, generation)
                    if marker.exists():
                        observed = json.loads(marker.read_text())
                        if validation and (observed.get('kind') != 'held-request'
                                           or observed.get('validation') != state['receipts']['validation']):
                            time.sleep(.05)
                            continue
                        if (observed.get('identity') == state['identity']
                                and observed.get('driver') == process.pid
                                and observed.get('generation') == generation
                                and observed.get('candidate') == state.get('candidate')
                                and observed.get('token') == process.driver_token
                                and observed.get('sequence', 0) > process.barrier_sequence):
                            process.barrier_sequence = observed['sequence']
                            return state
            time.sleep(.05)
        self.driver_failure(process, 'driver did not reach waiting ' + stage, deadline=deadline)

    def driver_failure(self, process, message, *, deadline):
        def bounded_file(path, limit):
            try:
                with path.open() as stream:
                    value = stream.read(limit + 1)
                return value[:limit] + (' <truncated>' if len(value) > limit else '')
            except OSError:
                return '<absent or unreadable>'

        persisted = bounded_file(self.state / 'run.json', 4096)
        fixture = bounded_file(self.db, 2048)
        returncode = process.poll()
        marker = Path(str(self.db) + '.controller-' + str(process.pid)).exists()
        if returncode is None:
            output = '<driver still running>'
        else:
            try:
                output = process.communicate(timeout=max(0, deadline - time.monotonic()))
            except subprocess.TimeoutExpired as error:
                output = ('capture deadline expired', error.output, error.stderr)
        output = repr(output)
        if len(output) > 1024:
            output = '<truncated output tail> ' + output[-1024:]
        self.fail(('%s; returncode=%r; controller_marker=%r; persisted_state=%s; '
                   'fixture=%s; output=%s' %
                   (message, returncode, marker, persisted, fixture, output))[:8192])

    def await_publication(self, process):
        state = self.await_stage(process, 'publication')
        generation = self.data()['control_generation']
        self.publish_assets(state)
        self.data(barrier_stage=None)
        self.release_barrier(process, 'publication', generation)
        return state

    def release_barrier(self, process, stage, generation):
        Path(str(self.barrier_path(process, stage, generation)) + '.release').touch()

    def test_one_real_invocation_drives_checks_merge_and_signed_publication(self):
        self.data(checks='pending', barrier_stage='checks',
                  jobs=[{'name': 'sign and publish', 'conclusion': None}])
        process = self.start_driver()
        state = self.await_stage(process, 'checks')
        identity = state['identity']
        generation = self.data()['control_generation']
        self.assertNotIn('merge', self.data()['effects'])
        # The next execute entry is blocked outside the transaction. Status is stable.
        before = (self.state / 'run.json').read_bytes()
        self.cli('status')
        self.assertEqual((self.state / 'run.json').read_bytes(), before)
        self.data(checks='pass', defer_merge=True, barrier_stage='merge')
        self.release_barrier(process, 'checks', generation)
        state = self.await_stage(process, 'merge')
        generation = self.data()['control_generation']
        self.assertEqual(self.data()['effects'].count('merge'), 1)
        self.assertIsNone(process.poll(), self.driver_diagnostics(process, 'merge'))
        # Only this parent acknowledgement changes OPEN to MERGED.
        pr = self.data()['pr']
        self.assertEqual(pr['state'], 'OPEN')
        pr.update(state='MERGED', mergeCommit={'oid': state['candidate']})
        self.data(pr=pr, merged=state['candidate'], defer_merge=False,
                  barrier_stage='publication')
        self.git('--git-dir', self.remote, 'update-ref', 'refs/heads/main', state['candidate'])
        self.publish_assets(state)
        self.release_barrier(process, 'merge', generation)
        state = self.await_stage(process, 'publication')
        generation = self.data()['control_generation']
        self.assertEqual(state['identity'], identity)
        self.assertIsNone(process.poll(), self.driver_diagnostics(process, 'publication'))
        self.assertNotIn('download', self.data()['effects'])
        self.assertFalse(state.get('published', False))
        self.data(jobs=[{'name': 'sign and publish', 'conclusion': 'success'},
                        {'name': 'pin the release in .af/af.lock', 'conclusion': 'failure'}],
                  barrier_stage=None)
        self.release_barrier(process, 'publication', generation)
        try:
            out, err = process.communicate(timeout=self.DRIVER_COMMUNICATE_TIMEOUT)
        except subprocess.TimeoutExpired:
            self.fail('driver communicate timeout: ' + self.driver_diagnostics(process, 'ready'))
        self.assertEqual(process.returncode, 0, self.driver_diagnostics(process, 'ready'))
        self.assertFalse(any(process.truncated), 'driver output exceeded fixture capture bound')
        ready = json.loads(out)
        self.assertEqual(ready['identity'], identity)
        self.assertEqual(ready['status'], 'ready')
        self.assertEqual(ready['receipts']['checks']['status'], 'complete')
        self.assertTrue(ready['published'])
        self.assertEqual(ready['pin']['state'], 'PENDING')
        data = self.data()
        for effect in ('metadata', 'push', 'prepare', 'pr', 'merge'):
            self.assertEqual(data['effects'].count(effect), 1, effect)
        self.assertEqual(data['effects'].count('download'), len(state['plan']['policy']['targets']) + 3)
        self.assertEqual(data['metadata_check_runs'], 1)

    def test_one_full_invocation_waits_for_labeled_plan_after_opened_fast(self):
        self.data(ci_plan_labels=[], barrier_stage='checks', barrier_check='fast')
        process = self.start_driver(profile='full')
        self.await_stage(process, 'checks')
        generation = self.data()['control_generation']
        self.assertNotIn('merge', self.data()['effects'])
        self.data(ci_plan_labels=['release:full'], ci_plan_missing=True, ci_run_id=20,
                  ci_prior_run=True, barrier_check='missing')
        self.release_barrier(process, 'checks', generation)
        self.await_stage(process, 'checks')
        generation = self.data()['control_generation']
        self.assertNotIn('merge', self.data()['effects'])
        self.data(ci_plan_missing=False, barrier_stage='publication', barrier_publication='untagged')
        self.release_barrier(process, 'checks', generation)
        self.await_publication(process)
        out, err = process.communicate(timeout=self.DRIVER_COMMUNICATE_TIMEOUT)
        self.assertEqual(process.returncode, 0, err)
        ready = json.loads(out)
        self.assertTrue(ready['published'])
        self.assertEqual(ready['receipts']['checks']['checks'][0]['plan']['profile'], 'full')
        self.assertEqual(ready['receipts']['checks']['checks'][0]['run_id'], 20)
        self.assertEqual(self.data()['effects'].count('pr'), 1)
        self.assertEqual(self.data()['effects'].count('merge'), 1)
        self.cli('resume')
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_timeout_and_interrupt_resume_same_authorized_run(self):
        self.data(checks='pending', barrier_stage='checks')
        self.cli('rc')
        process = self.start_driver('resume', timeout=8)
        self.await_stage(process, 'checks')
        self.release_barrier(process, 'checks', self.data()['control_generation'])
        _, err = process.communicate(timeout=30)
        self.assertEqual(process.returncode, 124, err)
        state = self.state_value()
        self.assertEqual(state['status'], 'waiting')
        self.assertNotIn('failure', state)
        self.assertIn('driver_timeout', state['receipts']['checks']['next'])
        identity = state['identity']
        process = self.start_driver('resume')
        self.await_stage(process, 'checks')
        process.send_signal(signal.SIGTERM)
        self.release_barrier(process, 'checks', self.data()['control_generation'])
        _, err = process.communicate(timeout=30)
        self.assertEqual(process.returncode, 130, err)
        self.assertIn('operator_interrupted', self.state_value()['receipts']['checks']['next'])
        self.assertEqual(self.state_value()['status'], 'waiting')
        self.assertNotIn('failure', self.state_value())
        self.data(checks='pass', barrier_stage='publication', barrier_publication='untagged')
        process = self.start_driver('resume')
        self.await_publication(process)
        out, err = process.communicate(timeout=self.DRIVER_COMMUNICATE_TIMEOUT)
        self.assertEqual(process.returncode, 0, err)
        self.assertEqual(json.loads(out)['identity'], identity)
        self.assertEqual(self.data()['metadata_check_runs'], 1)
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_interrupt_between_stages_keeps_successful_validation_receipt(self):
        self.data(barrier_stage='validation')
        process = self.start_driver()
        state = self.await_stage(process, 'validation')
        receipt = copy.deepcopy(state['receipts']['validation'])
        identity, candidate = state['identity'], state['candidate']
        self.assertEqual(receipt['status'], 'complete')
        generation = self.data()['control_generation']
        marker = json.loads(self.barrier_path(process, 'validation', generation).read_text())
        self.assertEqual(marker['kind'], 'held-request')
        self.assertEqual(marker['command'][:4], ['gh', 'pr', 'list', '--head'])
        self.assertEqual(marker['command'][4], state['plan']['branch'])
        self.assertEqual(marker['validation'], receipt)

        def assert_before_publication():
            data = self.data()
            self.assertFalse(set(data.get('effects', [])) &
                             {'push', 'pr', 'merge', 'create-release', 'upload', 'publish', 'download'})
            self.assertIsNone(data.get('pr'))
            self.assertIsNone(data.get('merged'))
            self.assertFalse(data.get('releases'))
            self.assertFalse(data.get('assets'))
            self.assertFalse((self.state / 'assets').exists())
            for git_args in (['--git-dir', self.remote], ['-C', self.source]):
                self.assertEqual(self.git(*git_args, 'for-each-ref', '--format=%(refname)',
                                          'refs/heads/release/', 'refs/tags/'), '')
            self.assertEqual(self.git('--git-dir', self.remote, 'rev-parse', 'main'), self.initial)
            current = self.state_value()
            self.assertEqual(current['identity'], identity)
            self.assertEqual(current['candidate'], candidate)
            self.assertEqual(current['receipts']['validation'], receipt)
            self.assertFalse(set(current['receipts']) & {'pr', 'checks', 'merge', 'publication'})

        assert_before_publication()
        # The held lookup has not returned, so there is no current PR response.
        self.assertFalse([e for e in self.data().get('observations', [])
                          if e['driver'] == process.pid and e['kind'] == 'pr'
                          and e.get('candidate') == candidate])
        process.send_signal(signal.SIGINT)
        self.release_barrier(process, 'validation', generation)
        _, err = process.communicate(timeout=30)
        self.assertEqual(process.returncode, 130, err)
        interrupted = self.state_value()
        self.assertEqual(interrupted['status'], 'waiting')
        self.assertEqual(interrupted['stage'], 'branch')
        self.assertIn('operator_interrupted', interrupted['receipts']['branch']['next'])
        self.assertNotIn('failure', interrupted)
        assert_before_publication()
        self.data(barrier_stage='publication', barrier_publication='untagged')
        process = self.start_driver('resume')
        self.await_publication(process)
        out, err = process.communicate(timeout=self.DRIVER_COMMUNICATE_TIMEOUT)
        self.assertEqual(process.returncode, 0, err)
        ready = json.loads(out)
        self.assertEqual(ready['identity'], identity)
        self.assertEqual(ready['candidate'], candidate)
        self.assertEqual(ready['receipts']['validation'], receipt)
        self.assertEqual(ready['status'], 'ready')
        self.assertTrue(ready['published'])
        self.assertEqual(ready['pin']['state'], 'PENDING')
        self.assertEqual(self.data()['metadata_check_runs'], 1)
        self.assertEqual(self.data()['effects'].count('metadata'), 1)
        for effect in ('push', 'pr', 'merge'):
            self.assertEqual(self.data()['effects'].count(effect), 1, effect)
        self.assertEqual(self.data()['effects'].count('download'), len(state['plan']['policy']['targets']) + 3)

    def test_default_driver_stops_for_validation_and_release_workflow_failures(self):
        self.data(metadata_check_fail=True)
        result = self.cli('rc', '--timeout', '30', drive=True, ok=False)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.state_value()['stage'], 'validation')
        self.assertNotIn('push', self.data().get('effects', []))
        self.data(metadata_check_fail=False, checks='fail')
        result = self.cli('resume', '--timeout', '30', drive=True, ok=False)
        self.assertIn('checks_rejected', result.stderr)
        self.data(checks='pass', jobs=[{'name': 'build linux', 'conclusion': 'failure'},
                                     {'name': 'sign and publish', 'conclusion': 'skipped'}])
        result = self.cli('resume', '--timeout', '30', drive=True, ok=False)
        self.assertIn('release_workflow_failed: build linux', result.stderr)
        # Failure is detected even before the tag or release exists.
        self.assertEqual(self.state_value()['status'], 'failed')
        self.assertFalse(self.state_value()['published'])
        self.data(jobs=[{'name': 'sign and publish', 'conclusion': 'skipped'}],
                  workflow_status='completed')
        self.assertIn('no successful publication join',
                      self.cli('resume', drive=True, ok=False).stderr)
        self.publish_assets(self.state_value())
        self.data(jobs=[{'name': 'sign and publish', 'conclusion': 'success'},
                        {'name': 'pin the release in .af/af.lock', 'conclusion': 'failure'}])
        ready = json.loads(self.cli('resume', drive=True).stdout)
        self.assertEqual(ready['status'], 'ready')
        self.assertNotIn('failure', ready)
        self.assertEqual(ready['pin']['state'], 'PENDING')

    def test_state_schema_parity_and_unknown_fields_fail_closed(self):
        import runpy
        module = runpy.run_path(str(ROOT / 'scripts/dev-release.py'))
        self.assertEqual(module['state_schema'](),
                         json.loads((ROOT / 'schemas/dev-release-run-v4.json').read_text()))
        self.cli('plan')
        path = self.state / 'run.json'
        state = json.loads(path.read_text())
        original_policy = state['plan']['policy']['schema']
        state['plan']['policy']['schema'] = 'af.dev-release-policy/2'
        state['identity'] = module['digest'](state['plan'])
        path.write_text(json.dumps(state))
        self.assertIn('foreign_state', self.cli('status', ok=False).stderr)
        state['plan']['policy']['schema'] = original_policy
        state['identity'] = module['digest'](state['plan'])
        state['schema'] = 'af.dev-release-run/3'
        path.write_text(json.dumps(state))
        self.assertIn('foreign_state', self.cli('resume', ok=False).stderr)
        state['schema'] = module['SCHEMA']
        # Valid v4 commit_identities and merge receipt fields must be accepted by status/validate_state.
        state['commit_identities'] = {
            'pr_head_sha': 'a' * 40,
            'synthetic_merge_sha': None,
            'merge_group_sha': None,
            'landed_sha': 'b' * 40,
            'peeled_tag_sha': None,
        }
        state['receipts']['merge'] = {
            'status': 'complete', 'at': 1, 'commit': 'b' * 40,
            'merge_method': 'squash', 'sha_preserved': False,
        }
        path.write_text(json.dumps(state))
        self.assertEqual(json.loads(self.cli('status').stdout)['commit_identities']['landed_sha'], 'b' * 40)
        # Invalid commit_identities, merge_method, sha_preserved, or merge fields on non-merge stage fail closed.
        bad_ci = dict(state, commit_identities={'pr_head_sha': 'not-a-sha'})
        path.write_text(json.dumps(bad_ci))
        self.assertIn('foreign_state', self.cli('status', ok=False).stderr)
        bad_method = json.loads(json.dumps(state))
        bad_method['receipts']['merge']['merge_method'] = 'rebase'
        path.write_text(json.dumps(bad_method))
        self.assertIn('foreign_state', self.cli('status', ok=False).stderr)
        bad_preserved = json.loads(json.dumps(state))
        bad_preserved['receipts']['merge']['sha_preserved'] = 'yes'
        path.write_text(json.dumps(bad_preserved))
        self.assertIn('foreign_state', self.cli('status', ok=False).stderr)
        bad_stage_field = json.loads(json.dumps(state))
        bad_stage_field['receipts']['preflight']['merge_method'] = 'squash'
        path.write_text(json.dumps(bad_stage_field))
        self.assertIn('foreign_state', self.cli('status', ok=False).stderr)
        state['unknown'] = True
        path.write_text(json.dumps(state))
        self.assertIn('foreign_state', self.cli('resume', ok=False).stderr)

    def test_initialization_refuses_remote_failure_even_with_local_cache(self):
        self.git('-C', self.source, 'remote', 'add', 'origin', 'git@github.com:o/r.git')
        shutil.rmtree(self.remote)
        result = self.cli('plan', ok=False)
        self.assertIn('local object cache acquired', result.stderr)
        self.assertIn('source_acquisition_failed', result.stderr)
        self.assertIn('retry 2/2', result.stderr)
        self.assertFalse((self.state / 'run.json').exists())
        self.assertFalse((self.state / 'cache-acquisition').exists())
        self.assertEqual(self.data().get('effects', []), [])

    def test_initialization_timeout_status_and_progress_without_a_plan(self):
        self.env['FAKE_GIT_FETCH_DELAY'] = '10'
        process = self.start_driver(timeout=3)
        deadline = time.monotonic() + 10
        while not (self.state / 'lock').exists() and process.poll() is None and time.monotonic() < deadline:
            time.sleep(0.02)
        status = self.cli('status')
        self.assertEqual(json.loads(status.stdout)['status'], 'initializing')
        self.assertFalse((self.state / 'run.json').exists())
        stdout, stderr = process.communicate(timeout=30)
        self.assertEqual(process.returncode, 124, stdout + stderr)
        self.assertIn('authoritative main/tag fetch started', stderr)
        self.assertNotIn('authoritative main/tag fetch complete', stderr)
        self.assertIn('no plan or authorization retained', stderr)
        self.assertFalse((self.state / 'cache-acquisition').exists())
        self.assertEqual(json.loads(self.cli('status').stdout)['status'], 'missing_run')

    def test_normal_initialization_automatically_seeds_and_planned_run_never_reseeds(self):
        self.git('-C', self.source, 'remote', 'add', 'origin', 'https://github.com/o/r.git')
        self.git('-C', self.source, 'tag', 'v999.0.0')
        (self.source / 'Cargo.toml').write_text('dirty caller')
        result = self.cli('plan')
        self.assertIn('local object cache acquired', result.stderr)
        self.assertIn('authoritative main/tag fetch started', result.stderr)
        self.assertIn('authoritative main/tag fetch complete', result.stderr)
        mirror = self.state / 'repository.git'
        self.assertEqual(self.git('--git-dir', mirror, 'rev-parse', 'refs/cache/caller-head'), self.initial)
        self.assertEqual(self.state_value()['plan']['version'], '0.15.1-rc.4')
        self.assertEqual(self.state_value()['plan']['source'], self.initial)
        self.assertEqual((self.source / 'Cargo.toml').read_text(), 'dirty caller')
        self.assertNotIn('cache acquisition', self.cli('plan').stderr)

    def test_incompatible_gh_refuses_fresh_plan_and_rc_without_effects(self):
        for mode in ('2.46.0', 'missing_bucket', 'error'):
            for command in ('plan', 'rc'):
                with self.subTest(mode=mode, command=command):
                    self.data(gh_capability=mode)
                    result = self.cli(command, ok=False)
                    self.assertIn('gh_capability: upgrade GitHub CLI', result.stderr)
                    self.assertIn('gh pr checks --required --json name,bucket,link', result.stderr)
                    self.assertNotIn('secret-fixture', result.stderr)
                    self.assertFalse((self.state / 'run.json').exists())
                    self.assertFalse((self.state / 'candidate').exists())
                    self.assertFalse(self.data().get('api_requests'))
                    self.assertFalse(self.data().get('effects'))
        self.assertEqual(self.data()['capability_probes'], 6)

    def test_existing_plan_rechecks_gh_before_authorization_or_effects(self):
        # Use the supported-release fixture's published RC3 pin, not a prospective
        # RC4 pin: the real --check-next guard must admit this plan first.
        self.cli('plan')
        before = (self.state / 'run.json').read_bytes()
        self.assertIsNone(self.state_value()['authorization'])
        self.data(gh_capability='2.46.0')
        for command in ('rc', 'resume'):
            result = self.cli(command, ok=False)
            self.assertIn('gh_capability', result.stderr)
            self.assertEqual((self.state / 'run.json').read_bytes(), before)
            self.assertFalse((self.state / 'candidate').exists())
            self.assertFalse(self.data().get('effects'))
        self.data(gh_capability='supported', formal_checks='fail')
        self.assertIn('checks_rejected', self.cli('rc', ok=False).stderr)
        self.assertNotIn('merge', self.data()['effects'])

    def test_incompatible_gh_resume_leaves_signed_release_and_receipts_untouched(self):
        self.cli('rc')
        self.publish_assets(self.state_value())
        before = (self.state / 'run.json').read_bytes()
        effects = self.data()['effects'][:]
        releases = self.data()['releases']
        refs = self.git('--git-dir', self.remote, 'show-ref')
        self.data(gh_capability='2.46.0')
        self.cli('status')  # Read-only inspection does not require the capability.
        result = self.cli('resume', ok=False)
        self.assertIn('gh_capability', result.stderr)
        self.assertEqual((self.state / 'run.json').read_bytes(), before)
        self.assertEqual(self.data()['effects'], effects)
        self.assertEqual(self.data()['releases'], releases)
        self.assertEqual(self.git('--git-dir', self.remote, 'show-ref'), refs)

    def test_gh_probe_timeout_is_bounded_and_redacted(self):
        module = runpy.run_path(str(ROOT / 'scripts/dev-release.py'))
        with mock.patch('subprocess.run', side_effect=subprocess.TimeoutExpired('gh', 10)) as call:
            with self.assertRaisesRegex(module['Refusal'], 'gh_capability: upgrade'):
                module['check_gh_capabilities']()
        self.assertEqual(call.call_args.kwargs['timeout'], 10)
        self.assertEqual(call.call_args.args[0], ['gh', 'pr', 'checks', '--required',
                                               '--json', 'name,bucket,link', '--help'])

    def test_plan_uses_canonical_repository_and_preserves_nested_queries(self):
        result = self.cli('plan', '--profile', 'full')
        self.assertIn('authoritative main/tag fetch complete', result.stderr)
        state = json.loads(result.stdout)
        self.assertEqual(state['plan']['source'], self.initial)
        self.assertIsNone(state['authorization'])
        self.assertEqual(state['receipts']['preflight']['status'], 'planned')
        data = self.data()
        requests = data['api_requests']
        self.assertEqual(requests[0], 'repos/o/r')
        self.assertEqual(requests.count('repos/o/r'), 1)
        self.assertNotIn('repos/o/r/', requests)
        for endpoint in ('actions/secrets?per_page=100&page=1',
                         'rules/branches/main?per_page=100&page=1',
                         'rulesets/1', 'actions/workflows/ci.yml',
                         'labels?per_page=100', 'releases?per_page=100&page=1'):
            with self.subTest(endpoint=endpoint):
                self.assertIn('repos/o/r/' + endpoint, requests)
        self.assertEqual(data.get('effects', []), [])

    def test_plan_dirty_caller_and_read_only_status(self):
        (self.source / 'Cargo.toml').write_text('dirty caller cannot supply bytes')
        result = self.cli('plan')
        state = json.loads(result.stdout)
        self.assertEqual(state['plan']['source'], self.initial)
        self.assertEqual(state['plan']['version'], '0.15.1-rc.4')
        self.assertIsNone(state['authorization'])
        self.assertEqual(self.data().get('effects', []), [])
        before = (self.state / 'run.json').read_bytes()
        self.cli('status')
        self.assertEqual((self.state / 'run.json').read_bytes(), before)
        self.cli('resume', ok=False)
        self.assertEqual((self.source / 'Cargo.toml').read_text(), 'dirty caller cannot supply bytes')

    def test_overridden_template_freezes_an_added_target_during_preparation_and_retry(self):
        target = 'i686-unknown-linux-musl'
        record = 'release-target-' + target
        path = self.source / RECORDS / (record + '.json')
        path.write_text(json.dumps({
            'schema_version': 1, 'id': record, 'kind': 'docs', 'title': record,
            'metadata': {'family': 'release-target', 'key': target},
            'body': json.dumps({'os': 'ubuntu-24.04', 'cross': 'zig-qemu', 'order': 40}),
        }))
        with mock.patch.object(sys.modules[__name__], 'ROOT', self.source):
            fixture = ReleaseCLI()
            self.addCleanup(fixture.doCleanups)
            fixture.setUp()

        planned = json.loads(fixture.cli('plan').stdout)
        self.assertIn(target, planned['plan']['policy']['targets'])
        self.assertNotIn(target, self.targets)
        fixture.data(checks='pending')
        fixture.cli('rc')
        prepared = fixture.state_value()
        self.assertEqual(prepared['stage'], 'checks')
        changelog = fixture.state / 'candidate/CHANGELOG.md'
        self.assertIn(fixture.archive_note, changelog.read_text().split('## [0.15.1-rc.3]', 1)[0])
        contract = fixture.state / 'candidate/scripts/release-contract.json'
        self.assertEqual(json.loads(contract.read_bytes())['source'], fixture.initial)
        snapshot = (contract.read_bytes(), changelog.read_bytes())
        fixture.cli('resume')
        self.assertEqual(fixture.state_value()['candidate'], prepared['candidate'])
        self.assertEqual((contract.read_bytes(), changelog.read_bytes()), snapshot)
        self.assertEqual(fixture.data()['metadata_check_runs'], 1)

    def test_release_notes_exclude_prior_release_and_keep_same_second_changes(self):
        previous = '- release: v0.15.1-rc.3 (#1)'
        changelog = self.source / 'CHANGELOG.md'
        changelog.write_text(changelog.read_text().replace(
            '## [0.15.1-rc.3] - today\n',
            '## [0.15.1-rc.3] - today\n\n### Changes\n\n' + previous + '\n'))
        (self.source / 'changelog.d/note.md').unlink()
        self.commit('previous release')
        self.git('-C', self.source, 'tag', 'v0.15.1-rc.3')
        released_at = int(self.git('-C', self.source, 'show', '-s', '--format=%ct', 'HEAD'))
        original_env = self.env
        try:
            for filename, note, offset in (
                ('same-second.md', '- A change merged in the release second.', 0),
                ('later.md', '- A later change.', 1),
            ):
                timestamp = str(released_at + offset) + ' +0000'
                self.env = {**original_env, 'GIT_AUTHOR_DATE': timestamp,
                            'GIT_COMMITTER_DATE': timestamp}
                (self.source / 'changelog.d' / filename).write_text(note + '\n')
                self.commit(filename)
                self.assertEqual(int(self.git('-C', self.source, 'show', '-s', '--format=%ct',
                                              'HEAD')), released_at + offset)
        finally:
            self.env = original_env
        self.git('-C', self.source, 'push', str(self.remote), 'main', '--tags')
        self.cli('rc')
        state = self.state_value()
        rendered = self.git('--git-dir', self.remote, 'show', state['candidate'] + ':CHANGELOG.md')
        fresh, history = rendered.split('## [0.15.1-rc.3]', 1)
        self.assertIn('## [0.15.1-rc.4]', fresh)
        self.assertIn('- A change merged in the release second.', fresh)
        self.assertIn('- A later change.', fresh)
        self.assertNotIn(previous, fresh, 'previous release PR must stay out of the new Changes')
        self.assertIn(previous, history, 'historical release notes must remain intact')

    def test_real_cut_reuses_exact_identity_and_pin_is_separate(self):
        self.cli('rc')
        state = self.state_value()
        self.assertEqual(state['stage'], 'publication')
        self.assertEqual(state['status'], 'waiting')
        self.assertEqual(self.data()['effects'].count('pr'), 1)
        self.cli('resume')
        self.assertEqual(self.data()['effects'].count('pr'), 1)
        self.assertEqual(self.data()['effects'].count('merge'), 1)
        self.assertEqual(self.git('-C', self.source, 'rev-parse', 'HEAD'), self.initial)
        self.publish_assets(state)
        self.cli('resume')
        ready = self.state_value()
        self.assertTrue(ready['published'])
        self.assertEqual(ready['pin']['state'], 'PENDING')
        self.assertEqual(ready['status'], 'ready')
        self.data(pins=[{'state': 'MERGED', 'url': 'https://example.test/pr/2'}])
        self.cli('resume')
        self.assertTrue(self.state_value()['published'])
        self.assertEqual(self.state_value()['pin']['state'], 'MERGED')

    def sign_sums(self, sums, version):
        sign_fixture_sums(self.secret_key, sums, version)

    def write_published_pin(self, version, publication=None):
        write_fixture_pin(self.source, self.targets, self.secret_key, version, publication)

    def publish_assets(self, state):
        tag = 'v' + state['plan']['version']
        self.git('--git-dir', self.remote, 'update-ref', 'refs/tags/' + tag, state['candidate'])
        assets = self.base / 'assets'
        assets.mkdir()
        names = [fixture_archive(state['plan']['version'], target)
                 for target in state['plan']['policy']['targets']]
        for name in names:
            (assets / name).write_bytes(name.encode())
        (assets / 'release-provenance.json').write_text(json.dumps({
            'schema': 'af.release-provenance/1', 'version': state['plan']['version'],
            'source': state['candidate'], 'repository': 'o/r',
            'run_id': str(self.data().get('release_run_id', 1))}))
        names.append('release-provenance.json')
        (assets / 'SHA256SUMS').write_text(''.join(hashlib.sha256((assets / n).read_bytes()).hexdigest() + '  ' + n + '\n' for n in names))
        self.sign_sums(assets / 'SHA256SUMS', state['plan']['version'])
        releases = self.data().get('releases', [])
        self.data(assets=str(assets), releases=[*releases, {
            'id': len(releases) + 1, 'tag_name': tag, 'draft': False,
            'prerelease': '-rc.' in tag, 'html_url': 'https://example.test/release',
            'assets': [{'name': n} for n in [*names, 'SHA256SUMS', 'SHA256SUMS.minisig']]}])

    def set_published_main(self, version):
        manifest = self.source / 'Cargo.toml'
        manifest.write_text('[workspace]\nexclude = ["scripts/vendor/devrec"]\n'
                            f'[workspace.package]\nversion = "{version}"\n')
        path = self.source / 'scripts/release-contract.json'
        declaration = json.loads(path.read_text())
        declaration['version'] = version
        path.write_text(json.dumps(declaration))
        self.write_published_pin(version)
        changelog = self.source / 'CHANGELOG.md'
        text = changelog.read_text()
        if f'## [{version}] - ' not in text:
            changelog.write_text(text.replace(
                '## [Unreleased]\n', f'## [Unreleased]\n\n## [{version}] - today\n\n{self.archive_note}\n'))
        if self.git('-C', self.source, 'status', '--porcelain'):
            self.commit('published source')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.git('--git-dir', self.remote, 'tag', 'v' + version, 'main')
        self.data(releases=[{'id': 1, 'tag_name': 'v' + version, 'draft': False,
                             'prerelease': '-rc.' in version}])

    def merge_release_pin(self, old, new, publication=None):
        self.git('-C', self.source, 'fetch', str(self.remote), 'main')
        self.git('-C', self.source, 'reset', '--hard', 'FETCH_HEAD')
        lock = self.source / '.af/af.lock'
        self.assertIn(f'version = "{old}"', lock.read_text())
        self.write_published_pin(new, publication)
        self.commit('reviewed release pin')
        self.git('-C', self.source, 'push', str(self.remote), 'main')

    def test_two_next_patch_rcs_and_explicit_stable_have_separate_runs(self):
        self.set_published_main('0.15.1')
        expected = ('0.15.2-rc.1', '0.15.2-rc.2', '0.15.2')
        previous = '0.15.1'
        for run_id, version in enumerate(expected, 1):
            with self.subTest(version=version):
                args = [] if previous == '0.15.1' else ['--new']
                if version == '0.15.2':
                    before = (self.state / 'run.json').read_bytes()
                    self.assertIn('version_conflict',
                                  self.cli('rc', '--version', version, ok=False).stderr)
                    self.assertEqual((self.state / 'run.json').read_bytes(), before)
                    args += ['--version', version]
                source = self.git('--git-dir', self.remote, 'rev-parse', 'main')
                self.data(release_run_id=run_id)
                self.cli('rc', *args)
                waiting = self.state_value()
                self.assertEqual(waiting['plan']['version'], version)
                self.assertEqual(waiting['plan']['source'], source)
                self.assertEqual(waiting['receipts']['checks']['checks'][0]['plan']['version'], version)
                self.assertFalse(waiting['published'])
                self.publish_assets(waiting)
                self.cli('resume')
                ready = self.state_value()
                self.assertTrue(ready['published'])
                self.assertEqual(ready['pin']['state'], 'PENDING')
                self.assertEqual(ready['identity'], waiting['identity'])
                self.merge_release_pin(previous, version, self.base / 'assets')
                shutil.rmtree(self.base / 'assets')
                previous = version
        self.assertEqual(self.data()['effects'].count('merge'), 3)
        self.assertEqual(len(list((self.state / 'history').glob('0.15.2-rc.*-*.json'))), 2)
        before = (self.state / 'run.json').read_bytes()
        self.assertIn('version_conflict', self.cli('rc', ok=False).stderr)
        self.assertEqual((self.state / 'run.json').read_bytes(), before)
        self.assertEqual(json.loads(self.cli('plan', '--new').stdout)['plan']['version'], '0.15.3-rc.1')

    def test_published_stable_allows_explicit_next_minor_rc(self):
        self.set_published_main('0.15.4')
        self.assertEqual(json.loads(self.cli('plan').stdout)['plan']['version'], '0.15.5-rc.1')
        self.assertEqual(json.loads(self.cli('plan', '--state', str(self.base / 'minor-state'),
                                             '--version', '0.16.0-rc.1').stdout)['plan']['version'],
                         '0.16.0-rc.1')

    def test_next_minor_respects_selected_line_inventory_on_plan_and_revalidation(self):
        self.set_published_main('0.15.4')
        published = self.data()['releases']
        self.git('--git-dir', self.remote, 'tag', 'v0.15.5-rc.9', 'main')
        self.git('--git-dir', self.remote, 'tag', 'v0.16.0-rc.2', 'main')
        draft = {'id': 2, 'tag_name': 'v0.16.0-rc.4', 'draft': True}
        release = {'id': 3, 'tag_name': 'v0.16.0-rc.6', 'draft': False, 'prerelease': True}
        stable = {'id': 4, 'tag_name': 'v0.16.0', 'draft': True}
        for version, additions, message in (
                ('0.16.0-rc.2', [], 'higher than all reserved RCs'),
                ('0.16.0-rc.3', [draft], 'higher than all reserved RCs'),
                ('0.16.0-rc.6', [release], 'higher than all reserved RCs'),
                ('0.16.0-rc.7', [stable], 'stable version on the selected line is already reserved')):
            with self.subTest(version=version, additions=additions):
                self.data(releases=[*published, *additions])
                self.assertIn(message, self.cli('plan', '--version', version, ok=False).stderr)
                self.assertFalse((self.state / 'run.json').exists())

        version = '0.16.0-rc.7'
        self.data(releases=[*published, draft, release], checks='pending')
        self.cli('plan', '--version', version)
        self.cli('rc')
        self.assertEqual(self.state_value()['stage'], 'checks')
        self.data(checks='pass', releases=[*published, draft, release, stable])
        self.assertIn('stable version on the selected line is already reserved',
                      self.cli('resume', ok=False).stderr)
        self.assertEqual(self.state_value()['plan']['version'], version)
        self.assertNotIn('merge', self.data()['effects'])

    def test_next_minor_refuses_other_lines_direct_stable_and_unpublished_main(self):
        self.set_published_main('0.15.4')
        for version in ('0.17.0-rc.1', '1.0.0-rc.1', '0.16.1-rc.1', '0.15.4-rc.1',
                        '0.14.0-rc.1', '0.16.0-rc.01'):
            with self.subTest(version=version):
                self.assertIn('version_conflict', self.cli('plan', '--version', version, ok=False).stderr)
        self.assertIn('promotion_prerequisite',
                      self.cli('plan', '--version', '0.16.0', ok=False).stderr)
        self.data(releases=[])
        self.assertIn('fetched main must contain a published v0.15.4',
                      self.cli('plan', '--version', '0.16.0-rc.1', ok=False).stderr)
        self.assertFalse((self.state / 'run.json').exists())
        self.assertEqual(self.data().get('effects', []), [])

    def test_next_minor_stays_on_line_through_stable_promotion(self):
        self.set_published_main('0.15.4')
        previous = '0.15.4'
        for run_id, version in enumerate(('0.16.0-rc.1', '0.16.0-rc.2', '0.16.0'), 1):
            with self.subTest(version=version):
                self.data(release_run_id=run_id)
                if run_id == 1:
                    self.cli('rc', '--version', version)
                elif run_id == 2:
                    self.assertIn('version_conflict',
                                  self.cli('plan', '--state', str(self.base / 'other-state'),
                                           '--version', '0.17.0-rc.1', ok=False).stderr)
                    self.cli('rc', '--new')
                else:
                    self.cli('rc', '--new', '--version', version)
                waiting = self.state_value()
                self.assertEqual(waiting['plan']['version'], version)
                self.publish_assets(waiting)
                self.cli('resume')
                self.assertTrue(self.state_value()['published'])
                self.merge_release_pin(previous, version, self.base / 'assets')
                shutil.rmtree(self.base / 'assets')
                previous = version

    def test_next_patch_respects_inventory_and_preserves_a_late_draft(self):
        self.set_published_main('0.15.1')
        published = self.data()['releases']
        self.git('--git-dir', self.remote, 'tag', 'v0.15.2-rc.2', 'main')
        self.data(releases=[*published, {'id': 2, 'tag_name': 'v0.15.2-rc.3', 'draft': True}])
        self.assertIn('version_conflict',
                      self.cli('plan', '--version', '0.15.1-rc.4', ok=False).stderr)
        branch = 'refs/heads/release/v0.15.2-rc.4'
        self.git('--git-dir', self.remote, 'branch', 'release/v0.15.2-rc.4', 'main')
        self.assertIn('branch_collision', self.cli('plan', ok=False).stderr)
        self.git('--git-dir', self.remote, 'update-ref', '-d', branch)
        self.assertEqual(json.loads(self.cli('plan').stdout)['plan']['version'], '0.15.2-rc.4')
        releases = [*self.data()['releases'], {'id': 3, 'tag_name': 'v0.15.2-rc.4', 'draft': True}]
        self.data(releases=releases)
        self.assertIn('version_conflict', self.cli('rc', ok=False).stderr)
        self.assertEqual(self.state_value()['plan']['version'], '0.15.2-rc.4')
        self.assertEqual(self.data()['releases'], releases)
        self.assertNotIn('push', self.data()['effects'])
        self.assertNotIn('merge', self.data()['effects'])

    def test_stable_promotion_refuses_unpublished_superseded_and_unpinned_rcs(self):
        self.set_published_main('0.15.1-rc.8')
        release = self.data()['releases'][0]
        for releases, message in (
                ([{**release, 'draft': True}], 'promotion_prerequisite'),
                ([], 'promotion_prerequisite'),
                ([release, {'id': 2, 'tag_name': 'v0.15.1', 'draft': True}], 'version_conflict'),
                ([release, {'id': 2, 'tag_name': 'v0.15.1-rc.9', 'draft': True}], 'version_conflict')):
            with self.subTest(releases=releases):
                self.data(releases=releases)
                self.assertIn(message, self.cli('rc', '--version', '0.15.1', ok=False).stderr)
                self.assertFalse((self.state / 'run.json').exists())
        self.data(releases=[release])
        self.assertIn('promotion_prerequisite', self.cli('rc', '--version', '0.15.2', ok=False).stderr)
        self.git('--git-dir', self.remote, 'tag', '-f', 'v0.15.1-rc.8', self.initial)
        self.assertIn('promotion_prerequisite', self.cli('rc', '--version', '0.15.1', ok=False).stderr)
        self.git('--git-dir', self.remote, 'tag', '-f', 'v0.15.1-rc.8', 'main')
        self.merge_release_pin('0.15.1-rc.8', '0.15.1')
        self.assertIn('pin_prerequisite', self.cli('rc', '--version', '0.15.1', ok=False).stderr)
        self.merge_release_pin('0.15.1', '0.15.1-rc.8')
        self.merge_release_pin('0.15.1-rc.8', '0.15.1-rc.3')
        self.assertIn('pin_prerequisite', self.cli('rc', '--version', '0.15.1', ok=False).stderr)
        self.assertEqual(self.data().get('effects', []), [])

    def test_next_cut_requires_explicit_new_and_keeps_terminal_receipt(self):
        self.cli('rc')
        self.assertIn('unfinished_run', self.cli('plan', '--new', ok=False).stderr)
        self.publish_assets(self.state_value())
        self.cli('resume')
        # A separate reviewed pin PR, not publication, supplies the next prerequisite.
        self.merge_release_pin('0.15.1-rc.3', '0.15.1-rc.4', self.base / 'assets')
        self.cli('plan', '--new')
        self.assertEqual(self.state_value()['plan']['version'], '0.15.1-rc.5')
        self.assertEqual(len(list((self.state / 'history').glob('0.15.1-rc.4-*.json'))), 1)
        self.assertFalse((self.state / 'candidate').exists())

    def test_prospective_pin_fails_before_gate_or_authority_from_fetched_bytes(self):
        path = self.source / '.af/af.lock'
        correct = path.read_text()
        self.write_published_pin('0.15.1-rc.2')
        self.commit('old pin')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        path.write_text(correct)
        (self.source / 'scripts/af-pin.py').write_text('raise SystemExit(0)\n')
        result = self.cli('rc', ok=False)
        self.assertIn('pin_prerequisite', result.stderr)
        self.assertIn('separate reviewed published-release pin PR', result.stderr)
        self.assertFalse((self.state / 'run.json').exists())
        self.assertFalse((self.state / 'candidate').exists())
        self.assertEqual(self.data().get('metadata_check_runs', 0), 0)
        self.assertFalse(self.data().get('effects'))

    def test_prospective_pin_rejects_tampered_signed_evidence(self):
        evidence = self.source / '.af/release-checksums/v0.15.1-rc.3/SHA256SUMS'
        lines = evidence.read_text().splitlines(keepends=True)
        evidence.write_text(''.join(reversed(lines)))
        self.commit('reordered checksums without a new signature')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('pin_prerequisite', self.cli('plan', ok=False).stderr)
        self.assertFalse((self.state / 'run.json').exists())

    def test_prerequisite_diagnostics_are_bounded_and_redacted(self):
        (self.source / 'scripts/af-pin.py').write_text(
            'import sys\nsys.stderr.write("credential=secret-fixture\\n" * 1000)\nraise SystemExit(1)\n')
        self.commit('failing source checker')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        result = self.cli('rc', ok=False)
        self.assertIn('pin_prerequisite', result.stderr)
        self.assertNotIn('secret-fixture', result.stderr)
        self.assertLess(len(result.stderr), 2048)
        self.assertFalse((self.state / 'run.json').exists())
        self.assertEqual(self.data().get('metadata_check_runs', 0), 0)
        self.assertFalse(self.data().get('effects'))

    def test_source_pin_symlink_cannot_borrow_caller_evidence(self):
        path = self.source / '.af/af.lock'
        external = self.base / 'caller.lock'
        external.write_bytes(path.read_bytes())
        path.unlink()
        path.symlink_to(external)
        self.commit('redirected pin')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('pin_prerequisite', self.cli('rc', ok=False).stderr)
        self.assertFalse((self.state / 'run.json').exists())
        self.assertFalse(self.data().get('effects'))

    def test_prospective_yanked_and_missing_digest_through_cli(self):
        path = self.source / '.af/af.lock'
        self.write_published_pin('0.15.1-rc.2')
        changelog = self.source / 'CHANGELOG.md'
        changelog.write_text(changelog.read_text().replace('[0.15.1-rc.3] - today',
                                                        '[0.15.1-rc.3] - today [YANKED]'))
        self.commit('yanked newest release')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.cli('plan')
        self.assertIsNone(self.state_value()['authorization'])
        self.assertEqual(self.data().get('metadata_check_runs', 0), 0)
        self.state = self.base / 'missing-digest-state'
        path.write_text(path.read_text().replace('aarch64-apple-darwin =', 'unknown ='))
        self.commit('missing required digest')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('pin_prerequisite', self.cli('plan', ok=False).stderr)
        self.assertFalse((self.state / 'run.json').exists())
        self.assertFalse(self.data().get('effects'))

    def test_failed_local_new_retains_exact_evidence_and_separate_authority(self):
        self.data(metadata_check_fail=True)
        self.cli('rc', ok=False)
        original = (self.state / 'run.json').read_bytes()
        source = self.state_value()['plan']['source']
        (self.source / 'changelog.d/fix.md').write_text('- Corrected source.\n')
        self.commit('correct source')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.cli('rc', '--new', ok=False)
        second = (self.state / 'run.json').read_bytes()
        self.assertNotEqual(self.state_value()['plan']['source'], source)
        self.assertEqual(self.state_value()['authorization'], 'normal-release-pr-check-merge-and-signed-publication-v1')
        self.cli('plan', '--new')
        self.assertIsNone(self.state_value()['authorization'])
        self.assertCountEqual([p.read_bytes() for p in (self.state / 'history').iterdir()], [original, second])
        self.assertEqual(self.state_value()['plan']['version'], '0.15.1-rc.4')
        self.assertFalse((self.state / 'candidate').exists())
        self.assertNotIn('push', self.data().get('effects', []))

    def completed_local_failure(self, gate=False):
        # A real completed validation followed by refusal before branch intent.
        if gate:
            path = self.source / RECORDS / 'release-validation-030.json'
            validation_record(path, '030', ['scripts/verify.sh', '--profile', 'fast'])
            self.commit('declare test-local gate policy')
            self.git('-C', self.source, 'push', str(self.remote), 'main')
            self.data(fail_branch_lookup_after_validation=True)
        self.cli('plan')
        if not gate:
            self.git('--git-dir', self.remote, 'update-ref',
                     'refs/heads/release/v0.15.1-rc.4', self.initial)
        result = self.cli('rc', ok=False)
        self.assertIn('(exit 56)' if gate else 'branch_collision', result.stderr)
        state = self.state_value()
        self.assertEqual(state['stage'], 'validation')
        self.assertEqual(state['receipts']['validation']['status'], 'complete')
        self.assertTrue(state['receipts']['validation']['commands'])
        return state

    def test_captured_gate_validation_failure_archives_exact_receipt(self):
        previous = self.completed_local_failure(gate=True)
        commands = previous['receipts']['validation']['commands']
        self.assertEqual(commands[-1]['argv'], [
            'env', 'AF_GATE_TARGET_DIR=' + str(self.state.resolve() / 'candidate' / 'target'),
            'scripts/verify.sh', '--profile', 'fast'])
        self.assertEqual(self.data()['gate_runs'], 1)
        self.assertNotIn('branch', previous['receipts'])
        original = (self.state / 'run.json').read_bytes()
        # New fetched authority uses the ordinary metadata-only policy. The old
        # captured source, policy, controller and authorization stay in the archive.
        (self.source / RECORDS / 'release-validation-030.json').unlink()
        self.commit('restore ordinary metadata-only policy')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.data(fail_branch_lookup_after_validation=False, checks='pending')
        self.cli('rc', '--new')
        self.assertEqual([p.read_bytes() for p in (self.state / 'history').iterdir()], [original])
        current = self.state_value()
        self.assertNotEqual(current['plan']['source'], previous['plan']['source'])
        self.assertNotEqual(current['identity'], previous['identity'])
        self.assertEqual(current['stage'], 'checks')
        self.assertEqual(current['status'], 'waiting')
        self.assertEqual(self.data()['gate_runs'], 1)

    def test_complete_local_validation_failure_can_be_archived(self):
        self.completed_local_failure()
        original = (self.state / 'run.json').read_bytes()
        self.git('--git-dir', self.remote, 'update-ref', '-d', 'refs/heads/release/v0.15.1-rc.4')
        self.cli('plan', '--new')
        self.assertEqual([p.read_bytes() for p in (self.state / 'history').iterdir()], [original])
        self.assertFalse((self.state / 'candidate').exists())
        self.assertIsNone(self.state_value()['authorization'])
        self.assertNotIn('push', self.data().get('effects', []))

    def test_impossible_completed_validation_refuses_without_cleanup(self):
        baseline = self.completed_local_failure(gate=True)
        commands = baseline['receipts']['validation']['commands']
        cases = [[], commands[:-1], commands + commands[:1], list(reversed(commands)),
                 None, {}, [None], [{'argv': []}]]
        for field, value in (('argv', ['foreign-command']), ('exit', 1), ('exit', True),
                             ('stdout_sha256', 'malformed')):
            changed = copy.deepcopy(commands)
            changed[0][field] = value
            cases.append(changed)
        changed = copy.deepcopy(commands)
        changed[-1]['argv'][-1] = 'full'
        cases.append(changed)
        changed = copy.deepcopy(commands)
        changed[-1]['argv'][1] = 'AF_GATE_TARGET_DIR=/foreign/target'
        cases.append(changed)
        changed = copy.deepcopy(commands)
        changed[-1]['stdout_sha256'] = {'sha256': 'a' * 64}
        cases.append(changed)
        for invalid in cases:
            with self.subTest(commands=invalid):
                state = copy.deepcopy(baseline)
                state['receipts']['validation']['commands'] = invalid
                path = self.state / 'run.json'
                path.write_text(json.dumps(state))
                before = path.read_bytes()
                effects = self.data().get('effects', [])
                self.cli('plan', '--new', ok=False)
                self.assertEqual(path.read_bytes(), before)
                self.assertEqual(self.data().get('effects', []), effects)
                self.assertFalse((self.state / 'history').exists())
                self.assertTrue((self.state / 'candidate').exists())

        for stage in ('branch', 'publication'):
            with self.subTest(later_intent=stage):
                state = copy.deepcopy(baseline)
                state['receipts'][stage] = {'status': 'intent', 'at': 1}
                path.write_text(json.dumps(state))
                before = path.read_bytes()
                self.cli('rc', '--new', ok=False)
                self.assertEqual(path.read_bytes(), before)
                self.assertEqual(self.data().get('effects', []), effects)
                self.assertFalse((self.state / 'history').exists())
                self.assertTrue((self.state / 'candidate').exists())

    def test_new_refuses_active_ambiguous_or_later_state_unchanged(self):
        self.data(metadata_check_fail=True)
        self.cli('rc', ok=False)
        path = self.state / 'run.json'
        baseline = self.state_value()
        cases = [dict(status=status) for status in ('waiting', 'planned', 'intent', 'complete')]
        cases += [dict(stage='branch'), dict(published=False), dict(merged='a'*40),
                  dict(future_effect={}), dict(pin={'state': 'PENDING', 'url': 'https://example.test/pr'})]
        for stage in ('branch', 'pr', 'checks', 'merge', 'publication'):
            cases.append(dict(receipts={**baseline['receipts'], stage: {'status': 'intent', 'at': 1}}))
        cases.append(dict(receipts={**baseline['receipts'], 'validation':
            {**baseline['receipts']['validation'], 'url': 'https://example.test/pr'}}))
        cases.append(dict(receipts={**baseline['receipts'], 'preparation': {'status': 'complete', 'at': 1}}))
        cases.append(dict(receipts={**baseline['receipts'], 'validation': {'status': 'waiting', 'at': 1}}))
        cases.append(dict(receipts={**baseline['receipts'], 'validation': {
            'status': 'complete', 'at': 1, 'key': 'a'*64, 'commands': [{'publication': 'intent'}]}}))
        for change in cases:
            with self.subTest(change=change):
                path.write_text(json.dumps({**baseline, **change}))
                before = path.read_bytes()
                effects = self.data().get('effects', [])
                self.cli('plan', '--new', ok=False)
                self.assertEqual(path.read_bytes(), before)
                self.assertEqual(self.data().get('effects', []), effects)
                self.assertFalse((self.state / 'history').exists())
                self.assertTrue((self.state / 'candidate').exists())

    def test_new_refuses_foreign_receipt_before_reading(self):
        self.data(metadata_check_fail=True)
        self.cli('rc', ok=False)
        path = self.state / 'run.json'
        before = path.read_bytes()
        path.unlink()
        os.mkfifo(path, 0o600)
        result = subprocess.run([sys.executable, str(self.source / 'dev'), 'release', 'plan',
            '--new', '--repo', 'o/r', '--remote', str(self.remote), '--state', str(self.state)],
            cwd=self.source, env=self.env, capture_output=True, text=True, timeout=5)
        self.assertEqual(result.returncode, 1)
        self.assertTrue(stat.S_ISFIFO(path.lstat().st_mode))
        self.assertFalse((self.state / 'history').exists())
        path.unlink()
        external = self.base / 'foreign-receipt.json'
        external.write_bytes(before)
        path.symlink_to(external)
        self.cli('plan', '--new', ok=False)
        self.assertEqual(external.read_bytes(), before)
        self.assertFalse((self.state / 'history').exists())
        self.assertNotIn('push', self.data().get('effects', []))

    def test_archive_collision_and_foreign_cleanup_fail_closed(self):
        self.data(metadata_check_fail=True)
        self.cli('rc', ok=False)
        before = (self.state / 'run.json').read_bytes()
        history = self.state / 'history'
        history.mkdir(mode=0o700)
        archive = history / ('0.15.1-rc.4-' + hashlib.sha256(before).hexdigest() + '.json')
        archive.write_bytes(before + b' ')
        self.cli('plan', '--new', ok=False)
        self.assertEqual(archive.read_bytes(), before + b' ')
        self.assertEqual((self.state / 'run.json').read_bytes(), before)
        archive.unlink()
        history.rmdir()
        tree = self.state / 'candidate'
        moved = self.state / 'foreign'
        tree.rename(moved)
        tree.symlink_to(moved, target_is_directory=True)
        self.cli('plan', '--new', ok=False)
        self.assertEqual((self.state / 'run.json').read_bytes(), before)
        self.assertTrue(moved.exists())
        self.assertFalse(history.exists())

    def test_interrupted_archive_idempotent_and_history_bounded(self):
        self.data(metadata_check_fail=True)
        self.cli('rc', ok=False)
        before = (self.state / 'run.json').read_bytes()
        history = self.state / 'history'
        history.mkdir(mode=0o700)
        archive = history / ('0.15.1-rc.4-' + hashlib.sha256(before).hexdigest() + '.json')
        os.link(self.state / 'run.json', archive)
        for index in range(15):
            (history / (str(index) + '.json')).write_bytes(before)
        self.cli('rc', '--new', ok=False)
        self.assertEqual(archive.read_bytes(), before)
        current = (self.state / 'run.json').read_bytes()
        self.cli('plan', '--new', ok=False)
        self.assertEqual((self.state / 'run.json').read_bytes(), current)
        self.assertEqual(len(list(history.iterdir())), 16)

    def test_ambiguous_effects_reconcile_without_duplicate_prs(self):
        for effect in ('metadata', 'prepare', 'push', 'pr', 'merge'):
            for when in ('before', 'after'):
                with self.subTest(effect=effect, when=when):
                    # Each identity uses an independent local remote and owned state.
                    self.state = self.base / ('state-' + effect + '-' + when)
                    self.remote = self.base / ('remote-' + effect + '-' + when + '.git')
                    self.git('clone', '--bare', '--no-local', self.source, self.remote)
                    publish_fixture_db(self.db, {'remote': str(self.remote), 'source':str(self.source), 'crash': effect + ':' + when})
                    self.cli('rc', ok=False)
                    if effect == 'push':
                        state = self.state_value()
                        self.assertEqual(state['receipts']['branch']['status'], 'intent')
                        self.assertEqual(state['receipts']['branch']['commit'], state['candidate'])
                    self.cli('resume')
                    self.assertEqual(self.data()['effects'].count('push'), 1)
                    self.assertEqual(self.data()['effects'].count('pr'), 1)
                    self.assertEqual(self.data()['effects'].count('merge'), 1)
                    self.assertEqual(self.state_value()['status'], 'waiting')

    def test_release_push_never_updates_a_competing_branch(self):
        self.set_published_main('0.15.1-rc.3')
        published_remote = self.remote
        releases = self.data()['releases']
        for version, args in (('0.15.1-rc.4', ()), ('0.15.1', ('--version', '0.15.1'))):
            with self.subTest(version=version):
                self.state = self.base / ('state-' + version)
                self.remote = self.base / ('remote-' + version + '.git')
                self.git('clone', '--bare', '--no-local', published_remote, self.remote)
                publish_fixture_db(self.db, {'remote': str(self.remote), 'source': str(self.source),
                                             'releases': releases, 'compete_before_push': True})
                result = self.cli('rc', *args, ok=False)
                self.assertIn('command_failed: git push', result.stderr)
                state = self.state_value()
                ref = 'refs/heads/release/v' + version
                remote = ('--git-dir', self.remote)
                self.assertEqual(state['plan']['version'], version)
                source = state['plan']['source']
                self.assertEqual(self.git('--git-dir', self.state / 'repository.git',
                                          'rev-parse', state['candidate'] + '^'), source)
                self.assertEqual(self.git(*remote, 'rev-parse', ref), source)
                self.assertEqual(state['receipts']['branch']['status'], 'intent')
                self.assertEqual(state['receipts']['branch']['commit'], state['candidate'])
                self.assertIn('branch_collision', self.cli('resume', ok=False).stderr)
                self.assertEqual(self.git(*remote, 'rev-parse', ref), source)
                self.assertEqual(self.state_value()['identity'], state['identity'])
                self.assertFalse({'push', 'pr', 'merge'} & set(self.data()['effects']))

    def test_identical_foreign_branch_without_push_intent(self):
        self.set_published_main('0.15.1-rc.3')
        self.data(metadata_check_fail=True)
        self.cli('rc', '--version', '0.15.1', ok=False)
        state = self.state_value()
        self.assertNotIn('branch', state['receipts'])
        self.push_foreign_candidate(state)
        self.data(metadata_check_fail=False)
        self.assert_unowned_branch_refused(self.cli('resume', ok=False).stderr, state)

    def test_identical_foreign_branch_after_first_lookup(self):
        for interrupted in (False, True):
            with self.subTest(interrupted=interrupted):
                self.state = self.base / ('state-' + str(interrupted))
                self.remote = self.base / ('remote-' + str(interrupted) + '.git')
                self.git('clone', '--bare', '--no-local', self.source, self.remote)
                publish_fixture_db(self.db, {'remote': str(self.remote), 'source': str(self.source)})
                self.data(checks='fail')
                mode = 'first-lookup-interrupt' if interrupted else 'first-lookup'
                result = self.cli('rc', ok=False, drive=True, push_fault=mode)
                err = result.stderr
                if interrupted:
                    self.assertEqual(result.returncode, 130, err)
                    state = self.state_value()
                    self.assertEqual(state['receipts']['branch']['status'], 'waiting')
                    self.assertNotIn('commit', state['receipts']['branch'])
                    err = self.cli('resume', ok=False).stderr
                else:
                    self.assertEqual(result.returncode, 1, err)
                    snapshot = self.state / 'first-lookup.json'
                    self.assertTrue(snapshot.is_file(), err)
                    state = json.loads(snapshot.read_text())
                self.assert_unowned_branch_refused(err, state)

    def push_foreign_candidate(self, state):
        ref = 'refs/heads/' + state['plan']['branch']
        self.git('--git-dir', self.state / 'repository.git', 'push', str(self.remote),
                 state['candidate'] + ':' + ref)

    def assert_unowned_branch_refused(self, stderr, state):
        self.assertIn('branch_collision', stderr)
        current = self.state_value()
        self.assertEqual(current['identity'], state['identity'])
        self.assertEqual(current['receipts'].get('branch'), state['receipts'].get('branch'))
        self.assertFalse({'pr', 'checks', 'merge', 'publication'} & current['receipts'].keys())
        self.assertFalse({'push', 'pr', 'merge'} & set(self.data().get('effects', [])))
        ref = 'refs/heads/' + state['plan']['branch']
        self.assertEqual(self.git('--git-dir', self.remote, 'rev-parse', ref), state['candidate'])

    def test_branch_creation_requires_git_evidence(self):
        self.set_published_main('0.15.1-rc.3')
        published_remote = self.remote
        releases = self.data()['releases']
        refs = ('for-each-ref', '--format=%(objectname) %(refname)')
        original_refs = set(self.git('--git-dir', published_remote, *refs).splitlines())
        for version, args in (('0.15.1-rc.4', ()), ('0.15.1', ('--version', '0.15.1'))):
            for mode in ('compete', 'interrupt', 'timeout'):
                with self.subTest(version=version, mode=mode):
                    suffix = version + '-' + mode
                    self.state = self.base / ('state-' + suffix)
                    self.remote = self.base / ('remote-' + suffix + '.git')
                    self.git('clone', '--bare', '--no-local', published_remote, self.remote)
                    publish_fixture_db(self.db, {'remote': str(self.remote), 'source': str(self.source),
                                                 'releases': releases, 'checks': 'pending'})
                    result = self.cli('rc', *args, ok=False, push_fault=mode)
                    state = self.state_value()
                    self.assertEqual(state['plan']['version'], version)
                    receipt = state['receipts']['branch']
                    self.assertEqual(receipt['commit'], state['candidate'])
                    spec = state['candidate'] + ':refs/heads/' + state['plan']['branch']
                    if mode == 'compete':
                        self.assertEqual(result.returncode, 1, result.stderr)
                        self.assert_unowned_branch_refused(result.stderr, state)
                        self.assertEqual(receipt['status'], 'intent')
                        push = self.data()['push_result']
                        self.assertEqual(push['exit'], 0)
                        self.assertIn('=\t' + spec + '\t[up to date]', push['porcelain'])
                    elif mode == 'interrupt':
                        self.assertEqual(result.returncode, 130, result.stderr)
                        self.assertEqual(receipt['status'], 'waiting')
                        self.assertIn('operator_interrupted', receipt['next'])
                        self.assertNotIn('push_result', self.data())
                        self.assertEqual(set(self.git('--git-dir', self.remote, *refs).splitlines()), original_refs)
                        self.push_foreign_candidate(state)
                    else:
                        self.assertEqual(result.returncode, 124, result.stderr)
                        self.assertEqual(receipt['status'], 'waiting')
                        self.assertIn('driver_timeout', receipt['next'])
                        push = self.data()['push_result']
                        self.assertEqual(push['exit'], 0)
                        self.assertIn('*\t' + spec + '\t[new branch]', push['porcelain'])
                        self.assertEqual(self.data()['effects'].count('push'), 1)
                        self.assertNotIn('pr', self.data()['effects'])
                    expected_refs = original_refs | {
                        state['candidate'] + ' refs/heads/' + state['plan']['branch']}
                    self.assertEqual(set(self.git('--git-dir', self.remote, *refs).splitlines()), expected_refs)
                    if mode != 'timeout':
                        self.assert_unowned_branch_refused(self.cli('resume', ok=False).stderr, state)
                    else:
                        self.cli('resume')
                        current = self.state_value()
                        self.assertEqual(current['identity'], state['identity'])
                        receipt = current['receipts']['branch']
                        self.assertEqual(receipt['status'], 'complete')
                        self.assertEqual(receipt['commit'], state['candidate'])
                        self.assertRegex(receipt['creation'], '^[0-9a-f]{64}$')
                        self.assertEqual(self.data()['effects'].count('push'), 1)
                        self.assertEqual(self.data()['effects'].count('pr'), 1)
                    self.assertEqual(set(self.git('--git-dir', self.remote, *refs).splitlines()), expected_refs)
                    if mode == 'interrupt':
                        # A merged PR can survive automatic deletion of its head
                        # ref. That history cannot replace this run's proof.
                        ref = 'refs/heads/' + state['plan']['branch']
                        self.git('--git-dir', self.remote, 'update-ref', '-d', ref, state['candidate'])
                        self.data(pr_branch=state['plan']['branch'],
                                  pr={'number': 1, 'url': 'https://example.test/pr/1', 'state': 'MERGED',
                                      'headRefOid': state['candidate'], 'baseRefName': 'main',
                                      'mergeCommit': {'oid': state['candidate']}, 'isCrossRepository': False,
                                      'labels': [{'name': 'release:fast'}]})
                        result = self.cli('resume', ok=False)
                        self.assertIn('merged release PR has no verified branch creation', result.stderr)
                        current = self.state_value()
                        self.assertEqual(current['receipts']['branch'], receipt)
                        self.assertNotIn('publication', current['receipts'])

    def test_conflicting_source_version_and_foreign_branch(self):
        self.assertIn('authority_source_mismatch', self.cli('plan', '--source', '0' * 40, ok=False).stderr)
        self.cli('plan')
        self.assertIn('version_conflict', self.cli('rc', '--version', '0.15.1-rc.9', ok=False).stderr)
        self.git('--git-dir', self.remote, 'update-ref', 'refs/heads/release/v0.15.1-rc.4', self.initial)
        self.assertIn('branch_collision', self.cli('rc', ok=False).stderr)

    def test_old_features_and_executor_source_mismatch(self):
        p = self.source / 'crates/af-scenario/src/retention.rs'
        p.write_text('// old source')
        self.commit('old features')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('source_inclusion', self.cli('plan', ok=False).stderr)
        controller = self.source / 'scripts/release_policy.py'
        controller.write_text(controller.read_text() + '\n# unreviewed controller\n')
        self.assertIn('authority_source_mismatch', self.cli('plan', ok=False).stderr)

    def test_fetched_feature_receipts_and_ordered_refusals(self):
        policy = reviewed_policy(ROOT)
        first, second, *_ = policy['required_features']
        feature = self.source / 'crates/af-contracts/src/backlog.rs'
        feature.write_bytes(b' \t\r\n' + feature.read_bytes().replace(b'\n', b'\r\n') + b'\r\n\t ')
        self.commit('whitespace in fetched feature')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        state = json.loads(self.cli('plan').stdout)
        source = state['plan']['source']
        self.assertNotEqual(source, self.initial)
        expected = {name: hashlib.sha256(json.dumps(self.git(
            '--git-dir', self.remote, 'show', source + ':' + name), sort_keys=True).encode()).hexdigest()
                    for name in policy['required_features']}
        self.assertEqual(state['receipts']['preflight']['features'], expected)

        # A fresh plan using the same mirror must observe each changed main.
        (self.state / 'run.json').unlink()
        path = self.source / first
        original = path.read_bytes()
        later = self.source / second
        later_original = later.read_bytes()
        later.write_bytes(b'\xff')
        path.write_text('{malformed')
        self.commit('malformed schema before invalid text')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('source_inclusion: invalid required schema ' + first,
                      self.cli('plan', ok=False).stderr)

        later.write_bytes(later_original)
        path.unlink()
        self.commit('missing schema')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('command_failed: git -c (exit',
                      self.cli('plan', ok=False).stderr)

        path.mkdir()
        (path / 'child').write_bytes(original)
        self.commit('tree in place of required schema')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('source_inclusion: invalid required schema ' + first,
                      self.cli('plan', ok=False).stderr)
        self.assertFalse((self.state / 'run.json').exists())
        self.assertFalse((self.state / 'candidate').exists())
        self.assertFalse(self.data().get('effects'))

    def test_read_only_source_keeps_contract_mutations_in_owned_fixture(self):
        sealed = self.base / 'sealed'
        shutil.copytree(self.source, sealed, ignore=shutil.ignore_patterns('.git'))
        originals = {}
        for path in (sealed, *sealed.rglob('*')):
            mode = path.stat().st_mode
            if path.is_dir():
                self.addCleanup(path.chmod, mode)
            path.chmod(mode & ~0o222)
            originals[path] = (path.read_bytes() if path.is_file() else None,
                               path.stat().st_mode)
        # Run the real setup and admission/mutation paths with read-only inputs.
        # Only the nested test's fresh temporary fixture may receive writes.
        result = unittest.TestResult()
        with mock.patch.object(sys.modules[__name__], 'ROOT', sealed):
            unittest.TestSuite([
                ReleaseCLI('test_plan_dirty_caller_and_read_only_status'),
                ReleaseCLI('test_malformed_required_schema_identity_is_refused'),
            ]).run(result)
        self.assertEqual(result.testsRun, 2)
        self.assertTrue(result.wasSuccessful(), result.errors + result.failures)
        self.assertEqual({sealed, *sealed.rglob('*')}, set(originals))
        for path, (content, mode) in originals.items():
            if content is not None:
                self.assertEqual(path.read_bytes(), content, str(path))
            self.assertEqual(path.stat().st_mode, mode, str(path))

    def _check_current_contracts_and_captured_authority_slice(self, part, total):
        policy = reviewed_policy(ROOT)
        # Exercise fetched-source admission on every policy-listed file and token across shards.
        # Each mutation is committed to the disposable remote and restored before the next.
        items = list(policy['required_features'].items())[part::total]
        for name, tokens in items:
            path = self.source / name
            original = path.read_text()
            for token in tokens:
                with self.subTest(path=name, token=token):
                    self.assertIn(token, original)
                    path.write_text(original.replace(token, 'foreign-contract'))
                    self.commit('foreign feature')
                    self.git('-C', self.source, 'push', str(self.remote), 'main')
                    result = self.cli('plan', ok=False)
                    self.assertIn('source_inclusion', result.stderr)
                    self.assertIn(name, result.stderr)
                    self.assertFalse((self.state / 'candidate').exists())
                    self.assertFalse(self.data().get('effects'))
                    path.write_text(original)
            self.commit('restore feature')
        if part == 0:
            # Missing required schema paths must also fail before materialization.
            path = self.source / 'schemas/scenario-task-template-v2.json'
            original = path.read_bytes()
            path.unlink()
            self.commit('absent template contract')
            self.git('-C', self.source, 'push', str(self.remote), 'main')
            self.cli('plan', ok=False)
            self.assertFalse((self.state / 'candidate').exists())
            self.assertFalse(self.data().get('effects'))
            path.write_bytes(original)
            self.assertEqual(path.read_bytes(), original)

    def test_current_contracts_and_captured_authority_are_required_0(self):
        self._check_current_contracts_and_captured_authority_slice(0, 4)

    def test_current_contracts_and_captured_authority_are_required_1(self):
        self._check_current_contracts_and_captured_authority_slice(1, 4)

    def test_current_contracts_and_captured_authority_are_required_2(self):
        self._check_current_contracts_and_captured_authority_slice(2, 4)

    def test_current_contracts_and_captured_authority_are_required_3(self):
        self._check_current_contracts_and_captured_authority_slice(3, 4)

    def test_exact_native_and_performance_schema_identities_are_admitted(self):
        policy = reviewed_policy(ROOT)
        expected = {
            'schemas/scenario-v12.json': 'af/scenario@12',
            'schemas/performance-executor-v5.json': 'af.perf-executor/5',
            'schemas/performance-history-v2.json': 'af.perf-history/2',
            'schemas/performance-equivalence-v2.json': 'af.perf-equivalence/2',
            'schemas/performance-schedule-v3.json': 'af.perf-schedule/3',
        }
        for name, identity in expected.items():
            with self.subTest(schema=name):
                self.assertIn(identity, policy['required_features'][name])
                document = json.loads((self.source / name).read_text())
                self.assertEqual(document['properties']['schema']['const'], identity)
        self.cli('plan')
        self.assertEqual(self.state_value()['status'], 'planned')
        self.assertFalse((self.state / 'candidate').exists())
        self.assertFalse(self.data().get('effects'))

    def _check_declared_schema_identity_slice(self, part, total):
        import importlib.util
        spec = importlib.util.spec_from_file_location('release_contract', ROOT / 'scripts/release-contract.py')
        contract = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(contract)
        policy = reviewed_policy(ROOT)
        declaration_path = self.source / 'scripts/release-contract.json'
        original_declaration = declaration_path.read_bytes()
        schemas = [(name, tokens) for name, tokens in policy['required_features'].items()
                   if name.startswith('schemas/')][part::total]
        for name, tokens in schemas:
            expected = json.loads((self.source / name).read_bytes())['properties']['schema']['const']
            for declared in ('af/foreign@1', 'af.perf-foreign/1', expected.rstrip('0123456789') + '0'):
                with self.subTest(schema=name, declared=declared):
                    path = self.source / name
                    original = path.read_bytes()
                    document = json.loads(original)
                    expected = document['properties']['schema']['const']
                    document['properties']['schema']['const'] = declared
                    document['description'] = 'Retains expected identity: ' + expected
                    try:
                        path.write_text(json.dumps(document))
                        self.assertTrue(all(token in path.read_text() for token in tokens))
                        declaration = json.loads(original_declaration)
                        declaration['capabilities'] = contract.capabilities(self.source)
                        declaration_path.write_text(json.dumps(declaration))
                        # Rebinding bytes does not bypass generated performance schema parity.
                        # Controller identity admission must independently refuse both families.
                        if name.startswith('schemas/performance-'):
                            with self.assertRaisesRegex(ValueError, 'is stale'):
                                contract.check(self.source)
                        else:
                            self.assertEqual(contract.check(self.source), '0.15.1-rc.3')
                        self.commit('foreign declared identity with reviewed capabilities')
                        self.git('-C', self.source, 'push', str(self.remote), 'main')
                        result = self.cli('plan', ok=False)
                        self.assertIn('source_inclusion: foreign required schema identity ' + name, result.stderr)
                        self.assertFalse((self.state / 'candidate').exists())
                        self.assertFalse(self.data().get('effects'))
                    finally:
                        path.write_bytes(original)
                        declaration_path.write_bytes(original_declaration)
        self.commit('restore reviewed schemas')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.cli('plan')

    def test_declared_schema_identity_is_required_with_rebound_capabilities_0(self):
        self._check_declared_schema_identity_slice(0, 6)

    def test_declared_schema_identity_is_required_with_rebound_capabilities_1(self):
        self._check_declared_schema_identity_slice(1, 6)

    def test_declared_schema_identity_is_required_with_rebound_capabilities_2(self):
        self._check_declared_schema_identity_slice(2, 6)

    def test_declared_schema_identity_is_required_with_rebound_capabilities_3(self):
        self._check_declared_schema_identity_slice(3, 6)

    def test_declared_schema_identity_is_required_with_rebound_capabilities_4(self):
        self._check_declared_schema_identity_slice(4, 6)

    def test_declared_schema_identity_is_required_with_rebound_capabilities_5(self):
        self._check_declared_schema_identity_slice(5, 6)

    def test_malformed_required_schema_identity_is_refused(self):
        for name in ('schemas/scenario-v12.json', 'schemas/performance-executor-v5.json'):
            path = self.source / name
            original = path.read_bytes()
            for content in ('null', '{}', '{"properties": []}',
                            '{"properties": {"schema": {}}}', '{invalid json'):
                with self.subTest(schema=name, content=content):
                    path.write_text(content)
                    self.commit('malformed required schema')
                    self.git('-C', self.source, 'push', str(self.remote), 'main')
                    result = self.cli('plan', ok=False)
                    self.assertIn('source_inclusion: invalid required schema ' + name, result.stderr)
                    self.assertFalse((self.state / 'candidate').exists())
                    self.assertFalse(self.data().get('effects'))
            path.write_bytes(original)
        self.commit('restore required schemas')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.cli('plan')

    def test_release_pr_profile_drift_and_fork_are_refused(self):
        self.data(checks='pending')
        self.cli('rc')
        pr = self.data()['pr']
        pr['labels'] = [{'name': 'release:full'}]
        self.data(pr=pr)
        self.assertIn('profile_conflict', self.cli('resume', ok=False).stderr)
        pr['labels'] = [{'name': 'release:fast'}]
        pr['isCrossRepository'] = True
        self.data(pr=pr)
        self.assertIn('pr_collision', self.cli('resume', ok=False).stderr)
        self.assertNotIn('merge', self.data()['effects'])

    def test_closed_superseded_prepub_pr_does_not_block_recut(self):
        self.data(pr={
            'number': 99, 'url': 'https://example.test/pr/99', 'state': 'CLOSED',
            'isDraft': False, 'headRefOid': '0' * 40, 'baseRefName': 'main',
            'mergeCommit': None, 'isCrossRepository': False, 'labels': [],
        })
        self.cli('plan')
        self.data(checks='pending')
        self.cli('rc')
        pr = self.data()['pr']
        self.assertEqual(pr['state'], 'OPEN')
        pr['state'] = 'CLOSED'
        self.data(pr=pr)
        self.assertIn('pr_closed', self.cli('resume', ok=False).stderr)

    def test_planned_metadata_symlink_refused_before_materialization(self):
        target = self.base / 'untouched'
        target.write_text('outside tree')
        manifest = self.source / 'Cargo.toml'
        manifest.unlink()
        manifest.symlink_to(target)
        self.commit('foreign metadata symlink')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('planned_path', self.cli('plan', ok=False).stderr)
        self.assertEqual(target.read_text(), 'outside tree')
        self.assertFalse((self.state / 'candidate').exists())

    def test_missing_pin_is_independent_of_publication(self):
        self.data(no_pin=True)
        self.cli('rc')
        self.assertEqual(self.state_value()['pin']['state'], 'CREDENTIAL_MISSING')
        self.publish_assets(self.state_value())
        self.assertTrue(json.loads(self.cli('resume').stdout)['published'])
        self.assertEqual(self.state_value()['pin']['state'], 'CREDENTIAL_MISSING')

    def test_server_expected_base_prerequisite_before_effects(self):
        for flag in ('no_strict', 'bypass'):
            self.data(**{flag: True})
            self.assertIn('expected_base_prerequisite', self.cli('plan', ok=False).stderr)
            self.assertEqual(self.data().get('effects', []), [])
            self.data(**{flag: False})
        # Only the repository owner User with pull_request bypass mode is permitted.
        for bad_actors in (
            [{'actor_id': 42, 'actor_type': 'User', 'bypass_mode': 'always'}],
            [{'actor_id': 99, 'actor_type': 'User', 'bypass_mode': 'pull_request'}],
            [{'actor_id': 42, 'actor_type': 'RepositoryRole', 'bypass_mode': 'pull_request'}],
            [
                {'actor_id': 42, 'actor_type': 'User', 'bypass_mode': 'pull_request'},
                {'actor_id': 99, 'actor_type': 'User', 'bypass_mode': 'pull_request'},
            ],
        ):
            self.data(bypass_actors=bad_actors)
            self.assertIn('expected_base_prerequisite', self.cli('plan', ok=False).stderr)
            self.assertEqual(self.data().get('effects', []), [])
        self.data(
            repo_owner={'id': 42, 'type': 'Organization', 'login': 'o'},
            bypass_actors=[{'actor_id': 42, 'actor_type': 'User', 'bypass_mode': 'pull_request'}],
        )
        self.assertIn('expected_base_prerequisite', self.cli('plan', ok=False).stderr)
        self.data(
            repo_owner={'id': 42, 'type': 'User', 'login': 'o'},
            bypass_actors=[],
        )
        # Active required_status_checks with empty bypass and strict_required_status_checks_policy=False is accepted.
        plan = json.loads(self.cli('plan', '--format', 'json').stdout)
        self.assertEqual(plan['status'], 'planned')

    def test_server_owner_pull_request_bypass_is_accepted_on_plan_and_merge(self):
        self.data(
            repo_owner={'id': 42, 'type': 'User', 'login': 'o'},
            bypass_actors=[{'actor_id': 42, 'actor_type': 'User', 'bypass_mode': 'pull_request'}],
        )
        plan = json.loads(self.cli('plan', '--format', 'json').stdout)
        self.assertEqual(plan['status'], 'planned')
        self.assertEqual(self.data()['api_requests'].count('repos/o/r'), 1)
        # Drive an RC through merge (which rechecks merge_prerequisite without preflight).
        self.cli('rc')
        self.assertEqual(self.state_value()['receipts']['merge']['status'], 'complete')

    def assert_cheap_local_commands_reach_ci_wait(self, profile):
        self.data(checks='pending')
        self.cli('rc', '--profile', profile)
        state = self.state_value()
        expected = [
            ['python3', '-I', 'scripts/release-contract.py'],
            ['python3', '-I', 'scripts/performance/cli.py', 'harness-digest', '--check'],
        ]
        self.assertEqual(state['plan']['profile'], profile)
        self.assertEqual(state['plan']['policy']['validation'], expected)
        receipt = state['receipts']['validation']
        self.assertEqual(receipt['status'], 'complete')
        self.assertEqual([command['argv'] for command in receipt['commands']], expected)
        self.assertTrue(all(command['exit'] == 0 for command in receipt['commands']))
        self.assertEqual(self.data()['metadata_check_runs'], 1)
        self.assertEqual(self.data().get('gate_runs', 0), 0)
        self.assertEqual(self.data()['effects'].count('metadata'), 1)
        self.assertEqual(self.data()['effects'].count('pr'), 1)
        self.assertEqual(state['stage'], 'checks')
        self.assertEqual(state['receipts']['checks']['status'], 'waiting')
        self.assertNotIn('merge', self.data()['effects'])
        self.assertNotIn('download', self.data()['effects'])
        # A reconciliation reuses the successful exact command receipt.
        self.cli('resume')
        self.assertEqual(self.data()['metadata_check_runs'], 1)

    def test_fast_rc_runs_only_cheap_local_commands_before_ci_wait(self):
        self.assert_cheap_local_commands_reach_ci_wait('fast')

    def test_full_rc_runs_only_cheap_local_commands_before_ci_wait(self):
        self.assert_cheap_local_commands_reach_ci_wait('full')

    def test_full_profile_retains_full_workflow_and_policy(self):
        self.cli('rc', '--profile', 'full')
        state = self.state_value()
        self.assertEqual(state['plan']['profile'], 'full')
        self.assertEqual(state['plan']['policy']['validation'][-1][-1], '--check')
        self.assertEqual(state['receipts']['checks']['status'], 'complete')
        self.assertEqual(state['receipts']['validation']['status'], 'complete')

    def test_resolver_policy_uses_normalized_source_and_refuses_raw_digest(self):
        name = 'scripts/test-classes.py'
        resolver = self.source / name
        policy = reviewed_policy(self.source)
        raw = hashlib.sha256(resolver.read_bytes()).hexdigest()
        normalized = hashlib.sha256(resolver.read_text().strip().encode()).hexdigest()
        self.assertNotEqual(raw, normalized)
        self.assertEqual(policy['pr_validation']['source_files'][name], normalized)
        state = json.loads(self.cli('plan').stdout)
        self.assertEqual(state['plan']['policy']['pr_validation']['source_files'][name], normalized)
        # Exercise policy admission even when the altered plan's identity is consistent.
        state['plan']['policy']['pr_validation']['source_files'][name] = raw
        digest = runpy.run_path(str(self.source / 'scripts/dev-release.py'))['digest']
        state['identity'] = digest(state['plan'])
        (self.state / 'run.json').write_text(json.dumps(state))
        refusal = self.cli('rc', ok=False)
        self.assertIn('authority_source_mismatch: release resolver must match captured source',
                      refusal.stderr)
        self.assertFalse((self.state / 'candidate').exists())
        self.assertEqual(self.data().get('effects', []), [])

    def test_missing_workflow_policy_fails_preflight(self):
        self.data(ci_disabled=True)
        self.assertIn('validation_policy', self.cli('plan', ok=False).stderr)
        self.assertEqual(self.data().get('effects', []), [])

    def test_reviewed_validation_sources_admit_exact_bytes_and_refuse_drift(self):
        # Exercise the real fetched-source path, including the catalog's contract
        # coverage, rather than accepting a self-consistent fixture-only digest.
        self.cli('plan')
        self.assertEqual(self.data().get('effects', []), [])
        policy = reviewed_policy(ROOT)
        other = self.base / 'independent-validation-branch'
        self.git('clone', '--no-local', self.remote, other)
        for index, name in enumerate((path for path in policy['pr_validation']['source_files'] if path != 'devrec:test-catalog')):
            with self.subTest(source=name):
                self.state = self.base / ('drift-state-' + str(index))
                path = other / name
                original = path.read_text()
                # A blank line preserves workflow/resolver/catalog semantics but
                # still changes the exact bytes requiring renewed review.
                path.write_text(original.replace('\n', '\n\n', 1))
                self.git('-C', other, '-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
                         'commit', '-qam', 'change unreviewed validation source')
                self.git('-C', other, 'push', str(self.remote), 'main')
                error = self.cli('plan', ok=False).stderr
                self.assertIn('validation_policy: workflow semantics changed; review ' + name, error)
                self.assertEqual(self.data().get('effects', []), [])
                path.write_text(original)
                self.git('-C', other, '-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
                         'commit', '-qam', 'restore reviewed validation source')

    def test_unreviewed_devrec_interpreter_is_refused_before_effects(self):
        source = self.source / 'scripts/vendor/devrec/src/main.rs'
        source.write_bytes(source.read_bytes() + b'\n// unreviewed interpreter\n')
        result = self.cli('plan', ok=False)
        self.assertIn('authority_source_mismatch: vendored DevRec must match fetched source',
                      result.stderr)
        self.assertEqual(self.data().get('effects', []), [])

    def test_main_racing_merge_is_refused_by_server(self):
        self.data(strict_policy=True, race_merge=True)
        self.cli('rc', ok=False)
        self.assertEqual(self.data()['pr']['state'], 'OPEN')
        self.assertNotIn('merge', self.data()['effects'])
        self.assertIn('stale_main', self.cli('resume', ok=False).stderr)

    def assert_non_strict_race_refuses(self, race):
        self.data(race_merge=race)
        error = self.cli('rc', ok=False).stderr
        self.assertIn('merge_source_conflict', error)
        self.assertEqual(self.data()['pr']['state'], 'MERGED')
        state = self.state_value()
        self.assertEqual(state['stage'], 'merge')
        self.assertEqual(state['receipts']['merge']['status'], 'intent')
        self.assertIsNone(state.get('merged'))
        self.assertNotIn('publication', state['receipts'])

    def test_main_racing_merge_without_strict_policy_refuses_tree_neutral_advance(self):
        self.assert_non_strict_race_refuses(True)

    def test_main_racing_merge_without_strict_policy_refuses_tree_changing_advance(self):
        self.assert_non_strict_race_refuses('tree')

    def test_exact_ci_evidence_and_additional_formal_checks(self):
        self.data(ci_missing=True)
        self.cli('rc')
        self.assertEqual(self.state_value()['stage'], 'checks')
        for override in ({'head_sha':'0'*40}, {'event':'push'}, {'path':'.github/workflows/other.yml'},
                         {'pull_requests':[]}, {'run_attempt':2, 'status':'in_progress'}):
            self.data(ci_missing=False, ci_override=override)
            self.cli('resume')
            self.assertNotIn('merge', self.data()['effects'])
        self.data(ci_override={})
        for flag in ('ci_partial', 'ci_skipped'):
            self.data(**{flag:True})
            self.assertIn('checks_rejected', self.cli('resume', ok=False).stderr)
            self.data(**{flag:False})
        self.data(checks='cancel')
        self.assertIn('checks_rejected', self.cli('resume', ok=False).stderr)
        self.data(checks='pass', formal_checks='fail')
        self.assertIn('checks_rejected', self.cli('resume', ok=False).stderr)
        self.data(formal_checks='pending')
        self.cli('resume')
        self.assertNotIn('merge', self.data()['effects'])
        self.data(formal_checks='pass', ci_attempt=2, rerun_during_read=True)
        self.cli('resume')
        self.assertNotIn('merge', self.data()['effects'])
        self.data(rerun_during_read=False)
        self.cli('resume')
        self.assertEqual(self.state_value()['receipts']['checks']['checks'][0]['attempt'], 2)
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_retained_plan_profile_race_and_late_evidence(self):
        # Current labels are full, but the opened event actually resolved the fast default.
        self.data(ci_plan_labels=[])
        self.cli('rc', '--profile', 'full')
        self.assertEqual(self.data()['pr']['labels'], [{'name': 'release:full'}])
        self.assertNotIn('merge', self.data()['effects'])
        self.data(checks='cancel') # Label-triggered concurrency can cancel the older fast run.
        self.cli('resume')
        self.assertNotIn('merge', self.data()['effects'])
        self.data(checks='pass', ci_plan_labels=['release:full'], ci_plan_missing=True)
        self.cli('resume')
        self.assertNotIn('merge', self.data()['effects'])
        self.data(ci_plan_missing=False, artifact_attempt=3, ci_attempt=2)
        self.cli('resume')
        self.assertNotIn('merge', self.data()['effects'])
        self.data(artifact_attempt=2, ci_override={'path': '.github/workflows/ci.yml@refs/pull/1/merge'})
        self.cli('resume')
        evidence = self.state_value()['receipts']['checks']['checks'][0]
        self.assertEqual(evidence['plan']['profile'], 'full')
        self.assertIn('perf', evidence['plan']['selected'])
        self.assertNotEqual(evidence['plan']['sha'], self.state_value()['candidate'])
        self.assertEqual(evidence['attempt'], 2)
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_new_exact_run_during_evidence_read_waits_then_rejects_or_continues(self):
        self.data(new_run_during_read='pending')
        self.cli('rc')
        self.assertEqual(self.data()['ci_run_id'], 20)
        self.assertEqual(self.state_value()['stage'], 'checks')
        self.assertNotIn('merge', self.data()['effects'])
        self.cli('resume') # The newer run is still pending.
        self.assertNotIn('merge', self.data()['effects'])
        for conclusion in ('fail', 'cancel'):
            self.data(checks=conclusion)
            self.assertIn('checks_rejected', self.cli('resume', ok=False).stderr)
            self.assertNotIn('merge', self.data()['effects'])
        self.data(checks='pass')
        self.cli('resume')
        evidence = self.state_value()['receipts']['checks']['checks'][0]
        self.assertEqual(evidence['run_id'], 20)
        self.assertEqual(evidence['attempt'], 1)
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_cancelled_opened_run_without_plan_waits_for_labeled_full(self):
        self.data(checks='cancel', ci_plan_missing=True, ci_plan_labels=[])
        self.cli('rc', '--profile', 'full')
        self.assertEqual(self.state_value()['stage'], 'checks')
        self.assertNotIn('merge', self.data()['effects'])
        self.cli('resume') # No newer run or retained plan yet.
        self.assertNotIn('merge', self.data()['effects'])
        self.data(checks='fail') # Missing plans do not hide other failures.
        self.assertIn('checks_rejected', self.cli('resume', ok=False).stderr)
        self.assertNotIn('merge', self.data()['effects'])
        self.data(checks='cancel', ci_run_id=20, ci_prior_run=True, ci_plan_labels=['release:full'])
        self.cli('resume') # A cancelled run is still unclassified without its plan.
        self.assertNotIn('merge', self.data()['effects'])
        self.data(ci_plan_missing=False)
        self.assertIn('checks_rejected', self.cli('resume', ok=False).stderr)
        self.assertNotIn('merge', self.data()['effects'])
        self.data(checks='pass')
        self.cli('resume')
        evidence = self.state_value()['receipts']['checks']['checks'][0]
        self.assertEqual(evidence['run_id'], 20)
        self.assertEqual(evidence['plan']['profile'], 'full')
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_full_profile_creates_draft_labels_then_marks_ready_and_recovers(self):
        # Crash after draft creation, then after labeling, and prove resume finishes cleanly.
        self.data(crash='pr:after')
        self.assertNotEqual(self.cli('rc', '--profile', 'full', ok=False).returncode, 0)
        self.assertTrue(self.data()['pr']['isDraft'])
        self.assertEqual(self.data()['pr']['labels'], [])
        self.assertEqual(self.data()['pr_ops'], [['create', '--draft', []]])

        self.data(crash='pr_label:after')
        self.assertNotEqual(self.cli('resume', ok=False).returncode, 0)
        self.assertTrue(self.data()['pr']['isDraft'])
        self.assertEqual(self.data()['pr']['labels'], [{'name': 'release:full'}])

        self.data(crash='', checks='pass', ci_plan_labels=['release:full'])
        self.cli('resume')
        self.assertFalse(self.data()['pr']['isDraft'])
        self.assertEqual(self.data()['pr']['labels'], [{'name': 'release:full'}])
        self.assertEqual(self.data()['pr_ops'], [
            ['create', '--draft', []],
            ['edit', 'release:full'],
            ['ready'],
        ])
        self.assertEqual(self.data()['effects'].count('pr'), 1)
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_unlabeled_fast_pr_reuses_passing_run_behind_cancelled_duplicate(self):
        self.data(no_label=True, ci_run_id=20, ci_prior_run=True, ci_superseded=True,
                  checks='pending', ci_plan_missing=True, formal_checks='pending')
        self.cli('rc')
        self.assertEqual(self.data()['pr']['labels'], [])
        self.assertNotIn('merge', self.data()['effects'])

        self.data(checks='fail')
        self.assertIn('checks_rejected', self.cli('resume', ok=False).stderr)
        self.data(checks='cancel')
        self.cli('resume')
        self.assertNotIn('merge', self.data()['effects'])

        self.data(formal_checks='pass', ci_attempt=2, ci_plan_missing=False, artifact_attempt=1)
        for state, conclusion in (('cancel', 'cancelled'), ('skip', 'skipped')):
            self.data(checks=state)
            self.assertIn('checks_rejected: release CI ' + conclusion,
                          self.cli('resume', ok=False).stderr)
            self.assertNotIn('merge', self.data()['effects'])

        self.data(ci_plan_missing=True, checks='skip')
        self.cli('resume')
        evidence = self.state_value()['receipts']['checks']['checks'][0]
        self.assertEqual(evidence['run_id'], 10)
        self.assertEqual(evidence['plan']['profile'], 'fast')
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_complete_roster_and_exact_plan_fail_closed(self):
        self.data(ci_missing=True)
        self.cli('rc')
        self.data(ci_missing=False)
        for name in ('validation / class functional (ubuntu-latest)',
                     'validation / class e2e (ubuntu-latest)',
                     'validation / class uix (ubuntu-latest)',
                     'validation / container-probes',
                     'validation / telemetry-build-smoke',
                     'validation / telemetry-runtime-smoke'):
            self.data(missing_job=name)
            self.assertIn('incomplete or ambiguous', self.cli('resume', ok=False).stderr)
            self.assertNotIn('merge', self.data()['effects'])
        self.data(missing_job=None)
        for flag, value, error in (
                ('ci_partial_page', True, 'incomplete_observation'),
                ('ci_runs_partial_page', True, 'incomplete_observation'),
                ('ci_artifacts_partial_page', True, 'incomplete_observation'),
                ('ci_duplicate', True, 'incomplete or ambiguous'),
                ('ci_paginated', True, 'incomplete or ambiguous'),
                ('job_attempt', 0, 'identity/attempt'),
                ('plan_digest', 'sha256:'+'0'*64, 'download/digest'),
                ('ci_plan_override', {'catalog_sha256': '0'*64}, 'resolver/catalog'),
                ('ci_plan_override', {'sha': '0'*40}, 'source/base/tree'),
                ('ci_plan_override', {'version': '0.0.0'}, 'context/version'),
                ('ci_commit_override', {'parents': [{'sha':'0'*40}]}, 'source/base/tree'),
                ('ci_commit_override', {'tree': {'sha':'0'*40}}, 'source/base/tree')):
            self.data(**{flag:value})
            self.assertIn(error, self.cli('resume', ok=False).stderr)
            self.assertNotIn('merge', self.data()['effects'])
            self.data(**{flag:{} if isinstance(value, dict) else False if value is True else None})
        self.data(job_attempt=1)
        # Empty PR associations and wrong immutable workflow identity are never adopted.
        for override in ({'pull_requests': []}, {'workflow_id': 123}):
            self.data(ci_override=override)
            self.cli('resume')
            self.assertNotIn('merge', self.data()['effects'])
        self.data(ci_override={})
        self.cli('resume')
        jobs = self.state_value()['receipts']['checks']['checks'][0]['jobs']
        skipped = {j['name'] for j in jobs if j['conclusion'] == 'skipped'}
        self.assertEqual(skipped, {'validation / telemetry-build-smoke',
                                   'validation / telemetry-runtime-smoke'})

    def test_failed_native_reference_does_not_gate_release_pr(self):
        self.data(checks='fail', native_reference='failure', formal_checks='fail')
        self.assertIn('required PR checks failed', self.cli('rc', ok=False).stderr)
        self.assertNotIn('merge', self.data()['effects'])
        self.data(formal_checks='pass', skip_job='validation / lint')
        self.assertIn('rejected or skipped release validation', self.cli('resume', ok=False).stderr)
        self.assertNotIn('merge', self.data()['effects'])
        self.data(skip_job=None)
        self.cli('resume')
        jobs = self.state_value()['receipts']['checks']['checks'][0]['jobs']
        self.assertTrue(all(j['name'].startswith('validation / ') for j in jobs))
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_running_native_reference_does_not_delay_release_pr(self):
        self.data(checks='pending', native_reference='in_progress', missing_job='validation / lint')
        self.cli('rc')
        self.assertNotIn('merge', self.data()['effects'])
        self.data(missing_job=None)
        self.cli('resume')
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_resume_refuses_modified_resolver_or_catalog(self):
        self.data(ci_missing=True)
        self.cli('rc')
        record = min((self.source / RECORDS).glob('tests-binaries-*.json'),
                     default=self.source / RECORD_STATE / 'baseline.json')
        for name in ('scripts/test-classes.py', record.relative_to(self.source), 'scripts/release-observation.py'):
            path = self.source / name
            original = path.read_text()
            # A byte change to a valid record must be refused even when the projected
            # catalog is identical. Whitespace also exercises a compacted baseline.
            path.write_text(original + ('\n' if path == record else '# changed execution authority'))
            self.assertIn('authority_source_mismatch', self.cli('resume', ok=False).stderr)
            self.assertNotIn('merge', self.data()['effects'])
            path.write_text(original)
        self.data(ci_missing=False)
        self.cli('resume')
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_full_profile_cannot_exempt_telemetry(self):
        self.data(skip_job='validation / telemetry-runtime-smoke')
        self.assertIn('checks_rejected', self.cli('rc', '--profile', 'full', ok=False).stderr)
        self.assertNotIn('merge', self.data()['effects'])
        self.data(skip_job='validation / telemetry-build-smoke')
        self.assertIn('checks_rejected', self.cli('resume', ok=False).stderr)
        self.data(skip_job=None, missing_job='validation / class perf (ubuntu-latest)')
        self.assertIn('incomplete or ambiguous', self.cli('resume', ok=False).stderr)
        self.assertNotIn('merge', self.data()['effects'])

    def test_retired_release_policy_is_refused_before_effects(self):
        path = self.source / RECORDS / 'release-validation-010.json'
        validation_record(path, '010', {'schema': 'af.dev-release-policy/2'})
        self.commit('retired policy')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('policy_version', self.cli('plan', ok=False).stderr)
        self.assertEqual(self.data().get('effects', []), [])

    def test_permission_and_configuration_fail_before_validation(self):
        for field, message in (('deny', 'repository_permission'), ('no_secrets', 'runner_configuration'), ('no_label', 'release_label')):
            self.data(**{field: True})
            self.assertIn(message, self.cli('rc', '--profile', 'full', ok=False).stderr)
            self.assertNotIn('metadata', self.data().get('effects', []))
            self.data(**{field: False})

    def test_local_metadata_check_failure_and_version_collision_prevent_publication(self):
        self.git('--git-dir', self.remote, 'update-ref', 'refs/tags/v0.15.1-rc.4', self.initial)
        self.assertIn('version_conflict', self.cli('rc', '--version', '0.15.1-rc.4', ok=False).stderr)
        self.data(metadata_check_fail=True)
        self.cli('rc', ok=False)
        self.assertNotIn('push', self.data().get('effects', []))
        self.assertEqual(self.state_value()['stage'], 'validation')
        self.data(metadata_check_fail=False)
        self.cli('resume')

    def test_main_movement_and_rejected_checks(self):
        self.cli('plan')
        (self.source / 'new.txt').write_text('new main')
        self.commit('main moved')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('stale_main', self.cli('rc', ok=False).stderr)
        self.git('--git-dir', self.remote, 'update-ref', 'refs/heads/main', self.initial)
        self.data(checks='fail')
        self.assertIn('checks_rejected', self.cli('resume', ok=False).stderr)
        self.assertNotIn('merge', self.data()['effects'])
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.assertIn('stale_main', self.cli('resume', ok=False).stderr)
        self.git('--git-dir', self.remote, 'update-ref', 'refs/heads/main', self.initial)
        self.data(checks='pass')
        self.cli('resume')

    def test_duplicate_concurrent_invocation(self):
        self.cli('plan')
        process = subprocess.Popen([sys.executable, str(self.source / 'dev'), 'release', 'rc',
                    '--repo', 'o/r', '--remote', str(self.remote), '--state', str(self.state), '--step'],
                    env={**self.env, 'FAKE_DELAY': '.15'}, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            import time
            time.sleep(.1)
            result = self.cli('rc', ok=False)
            self.assertIn('concurrent_release', result.stderr)
        finally:
            _, err = process.communicate(timeout=30)
        self.assertEqual(process.returncode, 0, err)

    @staticmethod
    def old_releases():
        # These release records deliberately have no surviving tags or branches.
        return [{'id':100+i, 'tag_name':'v0.1.0-rc.'+str(i+1),
                 'draft':True, 'assets':[]} for i in range(100)]

    def test_complete_release_reservation_and_secret_names(self):
        releases = self.old_releases() + [{'id':2, 'tag_name':'v0.15.1-rc.8'}]
        self.data(releases=releases, release_no_link=False)
        self.assertIn('version_conflict', self.cli('plan', '--version', '0.15.1-rc.8', ok=False).stderr)
        self.assertEqual(json.loads(self.cli('plan').stdout)['plan']['version'], '0.15.1-rc.9')

    def test_missing_release_links_refuse_reserved_later_tag(self):
        self.data(releases=self.old_releases()+[{'id':2, 'tag_name':'v0.15.1-rc.8', 'draft':True}],
                  release_no_link=True)
        self.assertIn('full release page lacks next metadata',
                      self.cli('plan', '--version', '0.15.1-rc.8', ok=False).stderr)
        self.assertEqual(self.data().get('effects', []), [])

    def test_release_collection_change_refuses_before_any_effect(self):
        self.data(releases=[{'id':1, 'tag_name':'v0.1.0', 'draft':False}],
                  release_change_after_read=True)
        self.assertIn('release collection changed', self.cli('plan', ok=False).stderr)
        self.assertEqual(self.data().get('effects', []), [])

    def test_exact_full_terminal_release_collection(self):
        self.data(releases=self.old_releases(), release_no_link=True)
        self.assertIn('incomplete_observation', self.cli('plan', ok=False).stderr)
        self.assertEqual(self.data().get('effects', []), [])

    def test_controller_reconciles_publication_on_later_release_page(self):
        self.cli('rc')
        self.publish_assets(self.state_value())
        releases = self.old_releases() + self.data()['releases']
        self.data(releases=releases, release_no_link=False, release_change_after_read=True)
        self.assertTrue(json.loads(self.cli('resume').stdout)['published'])
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_stable_omitted_third_release_page_refuses_before_effects(self):
        rows = [{'id':i, 'tag_name':'v0.1.0-rc.'+str(i+1)} for i in range(300)]
        rows[-1].update(tag_name='v0.15.1-rc.8', draft=True)
        self.data(releases=rows, release_omit_later_next=True)
        # Identical observations on repeated attempts must never authorize planning.
        for _ in range(2):
            self.assertIn('contradictory release end',
                          self.cli('plan', '--version', '0.15.1-rc.8', ok=False).stderr)
            self.assertEqual(self.data().get('effects', []), [])

    def test_release_observation_refuses_partial_missing_duplicate_and_over_budget(self):
        for no_link, flag in ((False, 'release_partial'),
                              (False, 'release_missing_page'), (False, 'release_duplicate'),
                              (True, 'release_missing_page'), (True, 'release_duplicate'),
                              (True, 'release_malformed')):
            with self.subTest(no_link=no_link, flag=flag):
                self.data(releases=self.old_releases() + [{'id':2, 'tag_name':'v0.15.1-rc.8'}],
                          release_no_link=no_link, **{flag:True})
                self.cli('plan', ok=False)
                self.assertEqual(self.data().get('effects', []), [])
                self.data(**{flag:False})
        for rows in ([{'id':1, 'tag_name':'v0.15.1-rc.8'}, {'id':2, 'tag_name':'v0.15.1-rc.8'}],
                     [{'tag_name':'v0.15.1-rc.8'}],
                     [{'id':i, 'tag_name':'v0.1.0-rc.'+str(i+1)} for i in range(1001)]):
            self.data(releases=rows)
            self.cli('plan', ok=False)
            self.assertEqual(self.data().get('effects', []), [])

    def test_secret_names_cross_default_and_explicit_page_boundaries(self):
        for count in (30, 100):
            self.state = self.base / ('state-secrets-'+str(count))
            rows = [{'name':'UNRELATED_'+str(i)} for i in range(count)]
            rows += [{'name':'MINISIGN_SECRET_KEY'}, {'name':'RELEASE_PIN_TOKEN'}]
            self.data(secret_rows=rows)
            self.cli('plan')
            self.assertIn('protected publication runner', self.state_value()['plan']['signing_readiness'])
        self.assertEqual(self.state_value()['pin']['state'], 'PENDING')

    def test_missing_pin_after_secret_name_boundary_is_independent(self):
        self.data(secret_rows=[{'name':'UNRELATED_'+str(i)} for i in range(100)] +
                  [{'name':'MINISIGN_SECRET_KEY'}])
        self.cli('rc')
        self.assertEqual(self.state_value()['pin']['state'], 'CREDENTIAL_MISSING')
        self.assertEqual(self.data()['effects'].count('merge'), 1)

    def test_secret_names_refuse_incomplete_and_duplicate_metadata(self):
        rows = [{'name':'UNRELATED_'+str(i)} for i in range(100)] + [{'name':'MINISIGN_SECRET_KEY'}]
        for flag in ('secret_duplicate', 'secret_missing_page', 'secret_partial',
                     'secret_missing_total', 'secret_changing_total'):
            with self.subTest(flag=flag):
                self.data(secret_rows=rows, **{flag:True})
                self.cli('plan', ok=False)
                self.assertEqual(self.data().get('effects', []), [])
                self.data(**{flag:False})

    def test_late_release_recovery_and_different_valid_signature(self):
        self.cli('rc')
        state = self.state_value()
        self.publish_assets(state)
        self.git('--git-dir', self.remote, 'update-ref', '-d', 'refs/tags/v0.15.1-rc.4')
        self.git('--git-dir', self.remote, 'update-ref', '-d', 'refs/heads/'+state['plan']['branch'])
        runner = self.base / 'runner'
        runner.mkdir()
        shutil.copytree(self.base / 'assets', runner / 'dist')
        for name in ('SHA256SUMS', 'SHA256SUMS.minisig'):
            shutil.move(runner / 'dist' / name, runner / name)
        (runner / 'install.sh').write_text('fixture installer')
        (runner / 'notes.md').write_text('reviewed notes')
        (runner / 'scripts').mkdir()
        shutil.copytree(ROOT / RECORD_STATE, runner / RECORD_STATE)
        (runner / 'crates/af/keys').mkdir(parents=True)
        # Real independent valid signatures for identical sums, using a disposable key.
        minisign = shutil.which('minisign')
        self.assertIsNotNone(minisign)
        (self.bin / 'minisign').unlink()
        (self.bin / 'minisign').symlink_to(minisign)
        secret = runner / 'key'
        public = runner / 'crates/af/keys/release.pub'
        def sign(*args):
            subprocess.run([minisign, *map(str, args)], check=True, capture_output=True)
        ed25519 = _minisign_ed25519_flags(minisign)
        sign('-G', '-W', *ed25519, '-s', secret, '-p', public)
        sums = runner / 'SHA256SUMS'
        signature = runner / 'SHA256SUMS.minisig'
        sign('-S', '-s', secret, '-m', sums, '-x', signature, '-t', 'original')
        retained = runner / 'retained'
        retained.mkdir()
        shutil.copytree(runner / 'dist', retained / 'dist')
        for name in ('SHA256SUMS', 'SHA256SUMS.minisig', 'install.sh'):
            shutil.copyfile(runner / name, retained / name)
        original = signature.read_bytes()
        sign('-S', '-s', secret, '-m', sums, '-x', signature, '-t', 'different valid signature')
        self.assertNotEqual(signature.read_bytes(), original)
        sign('-V', '-m', sums, '-x', signature, '-p', public)
        remote_assets = runner / 'remote'
        remote_assets.mkdir()
        shutil.copyfile(signature, remote_assets / signature.name)
        signature.write_bytes(original)
        target = {'id':1, 'tag_name':'v0.15.1-rc.4', 'target_commitish':state['candidate'],
                  'draft':True, 'assets':[{'name':signature.name}]}
        self.data(releases=self.old_releases()+[target], release_no_link=False, bundles=[], assets=str(remote_assets), effects=[])
        env = {**self.env, 'GH_REPO':'o/r', 'GITHUB_OUTPUT':str(runner / 'output')}
        def helper(name):
            return subprocess.run([sys.executable, '-I', str(ROOT / ('scripts/release-'+name+'.py')),
                                   target['tag_name'], state['candidate']], cwd=runner, env=env,
                                  capture_output=True, text=True)
        rejected = helper('publish')
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('conflicting published asset SHA256SUMS.minisig', rejected.stderr)
        self.assertNotIn('publish', self.data()['effects'])
        self.assertNotIn('create-release', self.data()['effects'])
        self.assertNotEqual((remote_assets / signature.name).read_bytes(), original)
        # An empty draft on page two still requires original retained bytes.
        target['assets'] = []
        self.data(releases=self.old_releases()+[target], effects=[])
        self.assertIn('original signed bundle unavailable', helper('bundle').stderr)
        self.assertEqual(signature.read_bytes(), original)
        for flag in ('release_missing_page', 'release_partial', 'release_duplicate'):
            self.data(release_no_link=(flag != 'release_partial'), **{flag:True})
            self.assertNotEqual(helper('bundle').returncode, 0)
            self.assertNotEqual(helper('publish').returncode, 0)
            self.assertEqual(self.data()['effects'], [])
            self.data(**{flag:False})
        self.data(release_no_link=False)
        bundle = {'id':5, 'name':'release-signed-'+target['tag_name']+'-'+state['candidate'],
                  'expired':False, 'workflow_run':{'id':1, 'head_sha':state['candidate']}}
        self.data(bundles=[{**bundle, 'expired':True}])
        self.assertIn('expired', helper('bundle').stderr)
        self.data(bundles=[bundle], bundle_dir=str(retained), release_change_after_read=True)
        signature.write_bytes(b'rebuilt signature')
        self.assertEqual(helper('bundle').returncode, 0)
        self.assertEqual(signature.read_bytes(), original)
        for path in retained.rglob('*'):
            if path.is_file():
                self.assertEqual((runner / path.relative_to(retained)).read_bytes(), path.read_bytes())
        self.assertEqual(helper('publish').returncode, 0)
        self.assertFalse(self.data()['releases'][-1]['draft'])
        # No record and no retained artifact is the legitimate first-run path.
        self.data(releases=[], bundles=[])
        self.assertEqual(helper('bundle').returncode, 0)
        self.assertIn('reused=false', (runner / 'output').read_text())

    def test_publication_effects_reconcile_without_clobber(self):
        self.cli('rc')
        state = self.state_value()
        self.publish_assets(state)
        originals = self.base / 'assets'
        for effect in ('create-release', 'upload', 'publish'):
            for when in ('before', 'after'):
                with self.subTest(effect=effect, when=when):
                    runner = self.base / (effect + '-' + when)
                    runner.mkdir()
                    shutil.copytree(originals, runner / 'dist')
                    for name in ('SHA256SUMS', 'SHA256SUMS.minisig'):
                        shutil.copyfile(originals / name, runner / name)
                        (runner / 'dist' / name).unlink()
                    (runner / 'install.sh').write_text('fixture installer')
                    (runner / 'notes.md').write_text('reviewed notes')
                    (runner / 'scripts').mkdir()
                    shutil.copytree(ROOT / RECORD_STATE, runner / RECORD_STATE)
                    (runner / 'crates/af/keys').mkdir(parents=True)
                    shutil.copyfile(self.source / 'crates/af/keys/release.pub', runner / 'crates/af/keys/release.pub')
                    remote_assets = runner / 'remote-assets'
                    remote_assets.mkdir()
                    self.data(releases=[], assets=str(remote_assets), crash=effect + ':' + when, effects=[])
                    command = [sys.executable, '-I', str(ROOT / 'scripts/release-publish.py'),
                               'v0.15.1-rc.4', state['candidate']]
                    env = {**self.env, 'GH_REPO': 'o/r', 'GITHUB_OUTPUT': str(runner / 'output')}
                    bundle = runner / 'retained'
                    bundle.mkdir()
                    shutil.copytree(runner / 'dist', bundle / 'dist')
                    for name in ('SHA256SUMS', 'SHA256SUMS.minisig', 'install.sh'):
                        shutil.copyfile(runner / name, bundle / name)
                    self.data(bundle_path='.github/workflows/release.yml@main' if when == 'after' else '.github/workflows/release.yml', bundle_dir=str(bundle), bundles=[{
                        'name':'release-signed-v0.15.1-rc.4-' + state['candidate'],
                        'id':5, 'expired':False, 'workflow_run':{'id':1, 'head_sha':state['candidate']}}])
                    first = subprocess.run(command, cwd=runner, env=env, capture_output=True, text=True)
                    self.assertNotEqual(first.returncode, 0, first.stdout)
                    # Model an entirely new workflow run: archive mtimes/build
                    # bytes and provenance run ID differ. Restore original signed
                    # bytes before asking the publisher to reconcile the draft.
                    archive = next((runner / 'dist').glob('*.tar.gz'))
                    archive.write_bytes(b'different rebuilt bytes')
                    provenance = runner / 'dist/release-provenance.json'
                    changed = json.loads(provenance.read_text()); changed['run_id'] = '2'
                    provenance.write_text(json.dumps(changed))
                    restored = subprocess.run([sys.executable, '-I', str(ROOT / 'scripts/release-bundle.py'),
                                              'v0.15.1-rc.4', state['candidate']],
                                             cwd=runner, env=env, capture_output=True, text=True)
                    self.assertEqual(restored.returncode, 0, restored.stderr)
                    self.assertEqual(json.loads(provenance.read_text())['run_id'], '1')
                    self.data(bundle_workflow_id=1)
                    foreign = subprocess.run([sys.executable, '-I', str(ROOT / 'scripts/release-bundle.py'),
                                              'v0.15.1-rc.4', state['candidate']],
                                             cwd=runner, env=env, capture_output=True, text=True)
                    self.assertIn('foreign workflow/source provenance', foreign.stderr)
                    self.assertNotEqual(foreign.returncode, 0)
                    self.data(bundle_workflow_id=339974639)
                    if effect == 'create-release' and when == 'before':
                        self.data(release_stale_after_create=True)
                    second = subprocess.run(command, cwd=runner, env=env, capture_output=True, text=True)
                    self.assertEqual(second.returncode, 0, second.stderr)
                    data = self.data()
                    self.assertEqual(data['effects'].count('create-release'), 1)
                    self.assertEqual(data['effects'].count('publish'), 1)
                    self.assertFalse(data['releases'][0]['draft'])
                    self.assertEqual(len({a['name'] for a in data['releases'][0]['assets']}), 7)
                    third = subprocess.run(command, cwd=runner, env=env, capture_output=True, text=True)
                    self.assertEqual(third.returncode, 0, third.stderr)
                    self.assertEqual(self.data()['effects'].count('upload'), 7)
                    # Expired/missing or foreign bundles never authorize rebuilt
                    # bytes to replace the original release assets.
                    bundle_row = self.data()['bundles'][0]
                    for bad in ([], [{**bundle_row, 'expired':True}],
                                [{**bundle_row, 'workflow_run':{'id':1, 'head_sha':'0'*40}}]):
                        self.data(bundles=bad)
                        rejected = subprocess.run([sys.executable, '-I', str(ROOT / 'scripts/release-bundle.py'),
                                                   'v0.15.1-rc.4', state['candidate']],
                                                  cwd=runner, env=env, capture_output=True, text=True)
                        self.assertNotEqual(rejected.returncode, 0)
                        self.assertEqual(self.data()['effects'].count('upload'), 7)


    def test_draft_incomplete_wrong_source_and_signature_refusals(self):
        self.cli('rc')
        state = self.state_value()
        self.publish_assets(state)
        data = self.data()
        data['releases'][0]['draft'] = True
        self.data(releases=data['releases'])
        self.cli('resume')
        self.assertFalse(self.state_value().get('published', False))
        data['releases'][0]['draft'] = False
        assets = data['releases'][0]['assets']
        data['releases'][0]['assets'] = []
        self.data(releases=data['releases'])
        self.assertIn('incomplete_artifacts', self.cli('resume', ok=False).stderr)
        data['releases'][0]['assets'] = assets
        self.data(releases=data['releases'], bad_signature=True)
        self.cli('resume', ok=False)
        self.data(bad_signature=False, crash='download:after')
        self.cli('resume', ok=False)
        self.cli('resume')
        provenance = self.base / 'assets/release-provenance.json'
        document = json.loads(provenance.read_text())
        document['source'] = self.initial
        provenance.write_text(json.dumps(document))
        import hashlib
        sums = self.base / 'assets/SHA256SUMS'
        lines = sums.read_text().splitlines()
        sums.write_text('\n'.join(
            hashlib.sha256(provenance.read_bytes()).hexdigest() + '  release-provenance.json'
            if line.endswith('release-provenance.json') else line for line in lines) + '\n')
        (sums.parent / 'SHA256SUMS.minisig').unlink()
        self.sign_sums(sums, state['plan']['version'])
        self.assertIn('artifact_provenance', self.cli('resume', ok=False).stderr)
        self.assertFalse(self.state_value()['published'])
        self.git('--git-dir', self.remote, 'update-ref', 'refs/tags/v0.15.1-rc.4', self.initial)
        self.assertIn('tag_collision', self.cli('resume', ok=False).stderr)

    def _prepare_manifest_fixture_source(self):
        shutil.copyfile(ROOT / 'scripts/release-manifest.py', self.source / 'scripts/release-manifest.py')
        pub_text = (self.source / 'crates/af/keys/release.pub').read_text(encoding='utf-8').strip()
        install_src = (ROOT / 'install.sh').read_text(encoding='utf-8')
        patched_install = re.sub(
            r"^RELEASE_PUB='[^']*'$",
            lambda _m: f"RELEASE_PUB='{pub_text}'",
            install_src,
            count=1,
            flags=re.M,
        )
        (self.source / 'install.sh').write_text(patched_install, encoding='utf-8')
        examples_dir = self.source / 'examples/golden-e2e'
        examples_dir.mkdir(parents=True, exist_ok=True)
        (examples_dir / '01-parallel-research.afl').write_text('// fixture afl\n', encoding='utf-8')
        self.commit('add release manifest tooling and installer fixture')
        self.git('-C', self.source, 'push', str(self.remote), 'main')
        self.initial = self.git('-C', self.source, 'rev-parse', 'HEAD')

    def _publish_real_tar_assets(self, state, *, exe_suffix=b''):
        import tarfile
        tag = 'v' + state['plan']['version']
        self.git('--git-dir', self.remote, 'update-ref', 'refs/tags/' + tag, state['candidate'])
        assets = self.base / 'real-assets'
        if assets.exists():
            shutil.rmtree(assets)
        assets.mkdir()
        names = []
        exe_digests = {}
        for target in state['plan']['policy']['targets']:
            name = fixture_archive(state['plan']['version'], target)
            names.append(name)
            exe = f'#!/bin/sh\necho af {state["plan"]["version"]} {target}\n'.encode() + exe_suffix
            exe_digests[target] = 'sha256:' + hashlib.sha256(exe).hexdigest()
            with tarfile.open(assets / name, 'w:gz', format=tarfile.USTAR_FORMAT) as bundle:
                info = tarfile.TarInfo(name='af')
                info.size = len(exe)
                info.mode = 0o755
                info.mtime = 1700000000
                bundle.addfile(info, io.BytesIO(exe))
        (assets / 'release-provenance.json').write_text(json.dumps({
            'schema': 'af.release-provenance/1', 'version': state['plan']['version'],
            'source': state['candidate'], 'repository': 'o/r',
            'run_id': str(self.data().get('release_run_id', 1))}))
        names.append('release-provenance.json')
        (assets / 'SHA256SUMS').write_text(
            ''.join(hashlib.sha256((assets / n).read_bytes()).hexdigest() + '  ' + n + '\n' for n in names))
        self.sign_sums(assets / 'SHA256SUMS', state['plan']['version'])
        releases = self.data().get('releases', [])
        self.data(assets=str(assets), releases=[*releases, {
            'id': len(releases) + 1, 'tag_name': tag, 'draft': False,
            'prerelease': '-rc.' in tag, 'html_url': 'https://example.test/release',
            'assets': [{'name': n} for n in [*names, 'SHA256SUMS', 'SHA256SUMS.minisig']]}])
        return exe_digests

    def _write_ga_receipts(self, source_sha, *, omit=(), include_ga19=False):
        rdir = self.base / 'ga-receipts'
        if rdir.exists():
            shutil.rmtree(rdir)
        rdir.mkdir()
        for ga_id in ('01', '06', '11', '18', '20', '21'):
            if ga_id in omit:
                continue
            d = rdir / f'GA-{ga_id}'
            d.mkdir()
            (d / 'receipt.json').write_text(json.dumps({
                'revision': 'GA-20261229.2', 'id': ga_id, 'source_sha': source_sha,
                'manifest_sha256': None, 'state': 'verified' if ga_id == '01' else 'accepted',
                'verifier': f'verifier-{ga_id}', 'checks': [f'GA {ga_id} passed'], 'blocker': None,
            }), encoding='utf-8')
        if include_ga19:
            d19 = rdir / 'GA-19'
            d19.mkdir()
            (d19 / 'receipt.json').write_text(json.dumps({
                'revision': 'GA-20261229.2', 'id': '19', 'source_sha': source_sha,
                'state': 'accepted', 'verifier': 'rogue', 'checks': ['disallowed'],
            }), encoding='utf-8')
        return rdir

    def _write_ga_grant(self, version, source_sha, *, signing=True):
        path = self.base / 'ga-grant.json'
        path.write_text(json.dumps({
            'schema': 'af.release-grant/1',
            'grant_id': 'ga-24-controller-grant',
            'approved_by': 'owner',
            'repository': 'o/r',
            'allowed_version': version,
            'allowed_source_sha': source_sha,
            'spend_limit_usd': 10.0,
            'af_task_tokens_limit': 1000000,
            'signing_authorized': signing,
            'expires_utc': '2026-12-31T23:59:59Z',
        }), encoding='utf-8')
        return path

    def test_controller_manifest_freeze_idempotent_reuse_and_fail_closed_controls(self):
        self._prepare_manifest_fixture_source()
        self.data(checks='pending')
        self.cli('rc')
        state = self.state_value()
        version = state['plan']['version']

        # Unsigned candidate refuses signed manifest without --provisional and leaves run.json intact.
        refused = self.cli('manifest', ok=False)
        self.assertIn('unsigned_candidate', refused.stderr)
        self.assertEqual(self.state_value()['status'], 'waiting')

        # Provisional rehearsal succeeds explicitly as mode='provisional'.
        prov = json.loads(self.cli('manifest', '--provisional').stdout)
        self.assertEqual(prov['manifest']['mode'], 'provisional')
        self.assertEqual(prov['manifest']['controller_run_identity'], state['identity'])

        # Complete merge and publish real signed tar.gz archives through controller.
        self.data(checks='pass')
        self.cli('resume')
        exe_digests = self._publish_real_tar_assets(self.state_value())
        ready = json.loads(self.cli('resume').stdout)
        self.assertEqual(ready['status'], 'ready')
        self.assertTrue(ready['published'])
        run_before = (self.state / 'run.json').read_text(encoding='utf-8')

        receipts = self._write_ga_receipts(self.initial)
        grant = self._write_ga_grant(version, self.initial)

        # Missing grant, excluded GA 19 receipt, and concurrent lock all fail closed.
        self.assertIn(
            'missing_grant',
            self.cli('manifest', '--receipts-dir', str(receipts), '--require-cut-gate', ok=False).stderr,
        )
        ga19_receipts = self._write_ga_receipts(self.initial, include_ga19=True)
        self.assertIn(
            'excluded_ga_receipt',
            self.cli('manifest', '--receipts-dir', str(ga19_receipts), '--grant', str(grant),
                     '--now-utc', '2026-12-29T12:00:00Z', '--require-cut-gate', ok=False).stderr,
        )
        receipts = self._write_ga_receipts(self.initial)

        import fcntl
        with (self.state / 'lock').open('a') as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            try:
                self.assertIn(
                    'concurrent_release',
                    self.cli('manifest', '--receipts-dir', str(receipts), '--grant', str(grant),
                             '--now-utc', '2026-12-29T12:00:00Z', '--require-cut-gate', ok=False).stderr,
                )
            finally:
                fcntl.flock(held, fcntl.LOCK_UN)

        # Freeze signed manifest via controller; verify exact identity, executables, and idempotent reuse.
        first = json.loads(self.cli(
            'manifest', '--receipts-dir', str(receipts), '--grant', str(grant),
            '--now-utc', '2026-12-29T12:00:00Z', '--require-cut-gate',
        ).stdout)
        manifest = first['manifest']
        self.assertEqual(manifest['mode'], 'signed')
        self.assertEqual(manifest['controller_run_identity'], ready['identity'])
        self.assertEqual(manifest['upstream_receipts']['required_ids'], ['01', '06', '11', '18', '20', '21'])
        for target, digest in exe_digests.items():
            self.assertEqual(manifest['artifacts'][target]['executable_sha256'], digest)

        # Duplicate identical request reuses exact manifest without adding a second charge.
        second = json.loads(self.cli(
            'manifest', '--receipts-dir', str(receipts), '--grant', str(grant),
            '--now-utc', '2026-12-29T12:00:00Z', '--require-cut-gate', '--resume-manifest',
        ).stdout)
        self.assertTrue(second['reused'])
        self.assertEqual(second['manifest']['manifest_sha256'], manifest['manifest_sha256'])
        self.assertEqual(second['qualification']['charge_count'], first['qualification']['charge_count'])

        # Tampering with retained signed asset fails closed without touching run.json.
        retained_archive = self.state / 'assets' / fixture_archive(version, self.targets[0])
        retained_archive.write_bytes(retained_archive.read_bytes() + b'tamper')
        self.assertIn(
            'archive_hash_mismatch',
            self.cli('manifest', '--receipts-dir', str(receipts), '--grant', str(grant),
                     '--now-utc', '2026-12-29T12:00:00Z', '--require-cut-gate', ok=False).stderr,
        )
        self.assertEqual((self.state / 'run.json').read_text(encoding='utf-8'), run_before)


class ReleasePRReruns(unittest.TestCase):
    def setUp(self):
        module = runpy.run_path(str(ROOT / 'scripts/dev-release.py'))
        self.refusal = module['Refusal']
        self.controller = module['Controller'](argparse.Namespace(repo='o/r'), ROOT)
        base, head, merge, tree = (char * 40 for char in 'abcd')
        self.pr = {'number': 1}
        self.workflow = {'id': 42}
        version = '0.15.3-rc.1'
        branch = 'release/v' + version
        self.controller.state = {'candidate': head, 'candidate_tree': tree, 'plan': {
            'source': base, 'branch': branch, 'version': version, 'profile': 'fast',
            'policy': {'pr_validation': {'workflow': 'ci.yml'}},
        }}
        self.controller.validation_policy = mock.Mock(return_value=self.workflow)
        self.ci_run = {'id': 20, 'run_attempt': 2, 'head_sha': head, 'workflow_id': 42,
                    'event': 'pull_request', 'path': '.github/workflows/ci.yml', 'head_branch': branch,
                    'status': 'completed', 'conclusion': 'success', 'pull_requests': [
                        {'number': 1, 'head': {'sha': head}, 'base': {'sha': base, 'ref': 'main'}}]}
        self.prior_run = dict(self.ci_run, id=10, run_attempt=1)
        self.commit = {'sha': merge, 'parents': [{'sha': base}, {'sha': head}], 'tree': {'sha': tree}}
        resolver = module['test_classes']
        plan = resolver.resolve([], 'release_pr', merge, version)
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, 'w') as bundle:
            bundle.writestr('plan.json', json.dumps(plan))
        self.archive = buf.getvalue()
        self.artifact = {'id': 201, 'name': 'validation-plan-20-1', 'expired': False,
                         'workflow_run': {'id': 20, 'head_sha': head},
                         'digest': 'sha256:' + hashlib.sha256(self.archive).hexdigest()}
        self.artifacts = [self.artifact]
        hosted = resolver.catalog()['hosted_checks']
        names = ['resolve', 'lint', 'base (ubuntu-latest)', 'check (ubuntu-latest)',
                 *('class %s (ubuntu-latest)' % kind for kind in plan['selected']), *hosted]
        self.jobs = {1: [
            {'id': index, 'name': 'validation / ' + name, 'run_id': 20, 'head_sha': head,
             'status': 'completed', 'conclusion': ('failure' if name == 'lint' else
                 'skipped' if name in hosted and hosted[name] not in plan['selected'] else 'success')}
            for index, name in enumerate(names, 1)],
            2: [{'id': 100, 'name': 'validation / lint', 'run_id': 20, 'head_sha': head,
                 'run_attempt': 2, 'status': 'completed', 'conclusion': 'success'}],
        }
        self.controller.api = mock.Mock(side_effect=self.api)
        self.enterContext(mock.patch('subprocess.run', side_effect=self.gh))

    def api(self, endpoint):
        path = endpoint.split('?', 1)[0]
        if path == 'actions/workflows/ci.yml/runs':
            key, rows = 'workflow_runs', [self.ci_run, self.prior_run]
        elif path == 'actions/runs/20/artifacts':
            key, rows = 'artifacts', self.artifacts
        elif path.startswith('actions/runs/20/attempts/') and path.endswith('/jobs'):
            key, rows = 'jobs', self.jobs[int(path.split('/')[4])]
        elif path == 'actions/runs/20':
            return self.ci_run
        elif path == 'git/commits/' + self.commit['sha']:
            return self.commit
        else:
            self.fail('unexpected API request ' + endpoint)
        return {key: rows, 'total_count': len(rows)}

    def gh(self, argv, **kwargs):
        if argv[:2] == ['gh', 'api']:
            self.assertIn(argv[2], ('repos/o/r/actions/artifacts/201/zip', 'repos/o/r/actions/artifacts/202/zip'))
            return subprocess.CompletedProcess(argv, 0, stdout=self.archive)
        self.assertEqual(argv[:4], ['gh', 'pr', 'checks', '1'])
        return subprocess.CompletedProcess(argv, 0, stdout='[]')

    def test_failed_jobs_rerun_uses_retained_plan_and_latest_job_executions(self):
        evidence, = self.controller.pr_checks(self.pr)
        self.assertEqual(evidence['run_id'], 20)
        self.assertEqual(evidence['attempt'], 2)
        self.assertEqual(evidence['plan_artifact']['name'], 'validation-plan-20-1')
        results = {job['name']: job for job in evidence['jobs']}
        self.assertEqual(results['validation / resolve']['id'], 1)
        self.assertEqual(results['validation / lint']['id'], 100)
        self.assertEqual(results['validation / lint']['conclusion'], 'success')
        self.assertEqual(len(results), len(self.jobs[1]))

    def test_cancelled_or_skipped_rerun_with_retained_plan_blocks_prior_success(self):
        for conclusion in ('cancelled', 'skipped'):
            with self.subTest(conclusion=conclusion):
                self.ci_run['conclusion'] = conclusion
                self.assertEqual(self.controller.latest_pr_run(self.pr, self.workflow), self.ci_run)
                with self.assertRaisesRegex(self.refusal, 'checks_rejected: release CI ' + conclusion):
                    self.controller.pr_checks(self.pr)
        self.artifacts.clear()
        self.assertEqual(self.controller.latest_pr_run(self.pr, self.workflow), self.prior_run)

    def test_latest_plan_within_current_attempt_takes_precedence(self):
        self.jobs[2].append({
            'id': 101, 'name': 'validation / resolve', 'run_id': 20,
            'head_sha': self.ci_run['head_sha'], 'run_attempt': 2,
            'status': 'completed', 'conclusion': 'success',
        })
        latest = dict(self.artifact, id=202, name='validation-plan-20-2')
        self.artifacts.extend([latest, dict(latest, id=203, name='validation-plan-20-3')])
        self.assertEqual(self.controller._resolve_validation_plan_artifact(self.ci_run), (latest, 2))
        self.assertEqual(self.controller.validation_plan_artifact(self.ci_run), latest)
        latest['expired'] = True
        with self.assertRaisesRegex(self.refusal, 'expired'):
            self.controller.validation_plan_artifact(self.ci_run)

    def test_newer_failure_or_foreign_job_cannot_reuse_success(self):
        job = self.jobs[2][0]
        earlier = next(job for job in self.jobs[1] if job['name'] == 'validation / lint')
        earlier['conclusion'] = 'success'
        for field, value, error in (('conclusion', 'failure', 'rejected or skipped'),
                                    ('run_id', 10, 'foreign CI job'),
                                    ('run_attempt', 1, 'duplicate job'),
                                    ('run_attempt', 3, 'exceeding listing attempt'),
                                    ('head_sha', '0' * 40, 'foreign CI job')):
            with self.subTest(field=field, value=value), mock.patch.dict(job, {field: value}):
                with self.assertRaisesRegex(self.refusal, error):
                    self.controller.pr_checks(self.pr)
        # When resolve reran in attempt 2 without an attempt-2 plan, attempt 1's plan cannot pass.
        with mock.patch.dict(job, {'name': 'validation / resolve'}):
            self.assertIsNone(self.controller.pr_checks(self.pr))
            # Even with an attempt-2 plan, attempt-1 downstream jobs are rejected as stale.
            self.artifacts.append(dict(self.artifact, id=202, name='validation-plan-20-2'))
            with self.assertRaisesRegex(self.refusal, 'stale downstream job'):
                self.controller.pr_checks(self.pr)


class MetadataObservation(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import importlib.util
        spec = importlib.util.spec_from_file_location('observation', ROOT / 'scripts/release-observation.py')
        cls.observation = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.observation)

    def test_release_headers_and_missing_pages_fail_closed(self):
        batch = [{'id':i, 'tag_name':'v1.0.0-rc.'+str(i+1)} for i in range(100)]
        next_link = 'Link: <https://api.github.com/repos/o/r/releases?per_page=100&page=2>; rel="next"'
        for response in ('[]', 'HTTP/2.0 403 Forbidden\n\n[]',
                         'HTTP/2.0 200 OK\nLink: invalid\n\n[]',
                         'HTTP/2.0 200 OK\n'+next_link+'\n\n[]',
                         'HTTP/2.0 200 OK\n'+next_link.replace('page=2', 'page=3')+'\n\n'+json.dumps(batch),
                         'HTTP/2.0 200 OK\n'+next_link.replace('"next"', '"last"')+'\n\n'+json.dumps(batch)):
            with self.subTest(response=response[:80]):
                with self.assertRaises(ValueError):
                    self.observation.releases(lambda _: response)
        responses = iter(['HTTP/2.0 200 OK\n'+next_link+'\n\n'+json.dumps(batch),
                          'HTTP/2.0 200 OK\n\n[]'])
        with self.assertRaises(ValueError):
            self.observation.releases(lambda _: next(responses))
        self.assertEqual(self.observation.releases(lambda _: 'HTTP/2.0 200 OK\r\n\r\n[]'), [])

    @staticmethod
    def release_response(rows, links=''):
        return 'HTTP/2.0 200 OK\n' + ('Link: '+links+'\n' if links else '') + '\n' + json.dumps(rows)

    @staticmethod
    def link(relation, page):
        return '<https://api.github.com/repos/o/r/releases?per_page=100&page='+str(page)+'>; rel="'+relation+'"'

    def test_stable_300_releases_cannot_hide_reserved_third_page(self):
        rows = [{'id':i, 'tag_name':'v'+str(i)} for i in range(300)]
        rows[-1].update(tag_name='reserved', draft=True)
        calls = []
        def read(endpoint):
            page = int(endpoint.split('page=')[-1])
            calls.append(page)
            links = ([self.link('next', 2), self.link('last', 3)] if page == 1
                     else [self.link('prev', 1)] if page == 2
                     else [self.link('prev', 2), self.link('first', 1)])
            return self.release_response(rows[(page-1)*100:page*100], ', '.join(links))
        for _ in range(2):
            with self.assertRaisesRegex(ValueError, 'contradictory release end'):
                self.observation.releases(read)
        self.assertEqual(calls, [1, 2, 1, 2])

    def test_terminal_evidence_matrix(self):
        for count in (0, 1, 99, 100, 101, 199, 200, 201, 300, 1000):
            for last in (False, True):
                for prev in (False, True):
                    with self.subTest(count=count, last=last, prev=prev):
                        rows = [{'id':i, 'tag_name':'v'+str(i)} for i in range(count)]
                        calls = []
                        def read(endpoint):
                            page = int(endpoint.split('page=')[-1])
                            calls.append(page)
                            links = []
                            if page*100 < count:
                                links.append(self.link('next', page+1))
                            if last:
                                links.append(self.link('last', max(1, (count+99)//100)))
                            if page > 1:
                                links.append(self.link('first', 1))
                                if prev:
                                    links.append(self.link('prev', page-1))
                            return self.release_response(rows[(page-1)*100:page*100], ', '.join(links))
                        accepted = (count <= 100 or prev) and (count == 0 or count % 100 != 0 or last)
                        if accepted:
                            self.assertEqual(self.observation.releases(read), rows)
                            self.assertEqual(calls, list(range(1, max(1, (count+99)//100)+1))*2)
                        else:
                            with self.assertRaisesRegex(ValueError, 'incomplete_observation'):
                                self.observation.releases(read)

    def test_pagination_relations_refuse_malformed_duplicate_and_contradictory(self):
        rows = [{'id':i, 'tag_name':'v'+str(i)} for i in range(200)]
        next_link = self.link('next', 2)
        for links in ([next_link, 'garbage'], [next_link, next_link],
                      [next_link, self.link('last', 1)], [self.link('last', 2)],
                      [next_link, self.link('prev', 1)], [next_link, self.link('first', 2)],
                      [next_link, self.link('last', 0)],
                      [next_link, self.link('last', 2).replace('page=2', 'page=2&page=3')],
                      [next_link, self.link('last', 2).replace('per_page=100', 'per_page=50')]):
            with self.subTest(links=links):
                with self.assertRaisesRegex(ValueError, 'incomplete_observation'):
                    self.observation.releases(lambda _: self.release_response(rows[:100], ', '.join(links)))
        for first_last, terminal_links in (
                (3, [self.link('prev', 1)]),  # Premature partial terminal.
                (3, [self.link('prev', 1), self.link('last', 2)]),
                (2, [self.link('prev', 1), self.link('last', 1)]),
                (2, [self.link('prev', 1), self.link('next', 3)]),
                (2, [self.link('prev', 1), self.link('prev', 1)]),
                (2, [self.link('prev', 2)]),
                (2, [self.link('prev', 1), self.link('first', 2)])):
            with self.subTest(first_last=first_last, terminal_links=terminal_links):
                responses = iter([self.release_response(rows[:100], next_link+', '+self.link('last', first_last)),
                                  self.release_response(rows[100:101], ', '.join(terminal_links))])
                with self.assertRaisesRegex(ValueError, 'incomplete_observation'):
                    self.observation.releases(lambda _: next(responses))

    def test_missing_metadata_cannot_hide_shifted_reserved_release(self):
        rows = [{'id':i, 'tag_name':'v1.0.0-rc.'+str(i+1)} for i in range(100)]
        reserved = {'id':100, 'tag_name':'v2.0.0', 'draft':True}
        # Reviewer example: delete the first row after page 1, moving reserved
        # from offset 100 to 99. Page 2 would now be empty.
        collection = rows + [reserved]
        calls = []
        def read(endpoint):
            calls.append(endpoint)
            page = int(endpoint.split('page=')[-1])
            batch = collection[(page-1)*100:page*100]
            if len(calls) == 1:
                del collection[0]
            return self.release_response(batch)
        with self.assertRaisesRegex(ValueError, 'full release page lacks next metadata'):
            self.observation.releases(read)
        self.assertEqual(len(calls), 1)  # Refuse before trusting an empty probe.

    def test_truncated_short_probe_and_empty_page_do_not_prove_completeness(self):
        rows = [{'id':i, 'tag_name':'v'+str(i)} for i in range(200)]
        calls = []
        def read(endpoint):
            calls.append(endpoint)
            page = int(endpoint.split('page=')[-1])
            batch = rows[(page-1)*100:page*100]
            if page == 2:
                batch = batch[:1]
            return self.release_response(batch)
        with self.assertRaisesRegex(ValueError, 'full release page lacks next metadata'):
            self.observation.releases(read)
        self.assertEqual(len(calls), 1)
        # Even with valid next metadata on page 1, a short terminal response
        # without its normal prev metadata cannot establish completeness.
        link = '<https://api.github.com/releases?per_page=100&page=2>; rel="next"'
        responses = iter([self.release_response(rows[:100], link),
                          self.release_response(rows[100:101]), self.release_response([])])
        with self.assertRaisesRegex(ValueError, 'missing release pagination metadata'):
            self.observation.releases(lambda _: next(responses))

    def test_release_links_never_supply_request_destinations(self):
        for count in (101, 200, 1000):
            with self.subTest(count=count):
                rows = [{'id':i, 'tag_name':'v'+str(i)} for i in range(count)]
                calls = []
                def read(endpoint):
                    calls.append(endpoint)
                    page = int(endpoint.split('page=')[-1])
                    links = []
                    for relation, number in [('next', page+1), ('prev', page-1),
                                             ('last', (count+99)//100), ('first', 1)]:
                        if (relation in ('next', 'last') and page*100 < count) or (relation in ('prev', 'first') and page > 1):
                            links.append('<https://untrusted.invalid/foreign?per_page=100&page='+str(number)+'>; rel="'+relation+'"')
                    return self.release_response(rows[(page-1)*100:page*100], ', '.join(links))
                self.assertEqual(self.observation.releases(read), rows)
                traversal = ['releases?per_page=100&page='+str(i+1) for i in range((count+99)//100)]
                self.assertEqual(calls, traversal * 2)

    def test_release_reread_detects_changed_collection(self):
        rows = [{'id':i, 'tag_name':'v'+str(i)} for i in range(101)]
        for change in ('delete', 'draft', 'tag'):
            with self.subTest(change=change):
                collection = [dict(row) for row in rows]
                calls = []
                def read(endpoint):
                    calls.append(endpoint)
                    page = int(endpoint.split('page=')[-1])
                    batch = collection[(page-1)*100:page*100]
                    links = ('<https://api.github.com/releases?per_page=100&page=2>; rel="next"'
                             if page == 1 else '<https://api.github.com/releases?per_page=100&page=1>; rel="prev"')
                    response = self.release_response(batch, links)
                    if len(calls) == 1:
                        if change == 'delete':
                            del collection[0]
                        elif change == 'draft':
                            collection[0]['draft'] = True
                        else:
                            collection[0]['tag_name'] = 'reserved'
                    return response
                with self.assertRaisesRegex(ValueError, 'incomplete_observation'):
                    self.observation.releases(read)

    def test_reread_detects_boundary_shift_with_normal_pagination(self):
        rows = [{'id':i, 'tag_name':'v'+str(i), 'draft':True} for i in range(202)]
        calls = []
        def read(endpoint):
            calls.append(endpoint)
            page = int(endpoint.split('page=')[-1])
            batch = rows[(page-1)*100:page*100]
            links = []
            if page*100 < len(rows):
                links.append('<https://api.github.com/releases?per_page=100&page='+str(page+1)+'>; rel="next"')
            if page*100 < len(rows):
                links.append(self.link('last', (len(rows)+99)//100))
            if page > 1:
                links += [self.link('prev', page-1), self.link('first', 1)]
            response = self.release_response(batch, ', '.join(links))
            if len(calls) == 1:
                del rows[0]
            return response
        with self.assertRaisesRegex(ValueError, 'release collection changed'):
            self.observation.releases(read)
        self.assertEqual(len(calls), 6)

    def test_complete_traversal_reread_compares_all_release_fields(self):
        rows = [{'id':i, 'tag_name':'v'+str(i), 'draft':False} for i in range(101)]
        calls = []
        def read(endpoint):
            calls.append(endpoint)
            page = int(endpoint.split('page=')[-1])
            link = '<https://api.github.com/releases?per_page=100&page='+str(2 if page == 1 else 1)+'>; rel="'+('next' if page == 1 else 'prev')+'"'
            response = self.release_response(rows[(page-1)*100:page*100], link)
            if len(calls) == 2:
                rows[-1]['draft'] = True
            return response
        with self.assertRaisesRegex(ValueError, 'release collection changed'):
            self.observation.releases(read)
        self.assertEqual(len(calls), 4)

    def test_release_traversal_budget(self):
        calls = []
        def read(endpoint):
            calls.append(endpoint)
            page = int(endpoint.split('page=')[-1])
            rows = [{'id':page*100+i, 'tag_name':'v'+str(page*100+i)} for i in range(100)]
            link = '<https://api.github.com/releases?per_page=100&page='+str(page+1)+'>; rel="next"'
            return self.release_response(rows, link)
        with self.assertRaisesRegex(ValueError, 'observation_budget'):
            self.observation.releases(read)
        self.assertEqual(len(calls), self.observation.MAX_PAGES)

    def test_names_metadata_totals_and_budget(self):
        for data in ({'secrets':[]}, {'total_count':True, 'secrets':[]},
                     {'total_count':1, 'secrets':[]}, {'total_count':0, 'secrets':[{'name':'KEY'}]},
                     {'total_count':1, 'secrets':[{'id':1}]},
                     {'total_count':2, 'secrets':[{'name':'KEY'}, {'name':'KEY'}]}):
            with self.subTest(data=data):
                with self.assertRaises(ValueError):
                    self.observation.pages(lambda _: data, 'actions/secrets', 'secrets', 'name')
        def api(endpoint):
            page = int(endpoint.split('page=')[-1])
            return {'total_count':1001, 'secrets':[{'name':'KEY_'+str(i)}
                    for i in range((page-1)*100, page*100)]}
        with self.assertRaisesRegex(ValueError, 'observation_budget'):
            self.observation.pages(api, 'actions/secrets', 'secrets', 'name')


class CacheAcquisition(unittest.TestCase):
    def setUp(self):
        import importlib.util
        from types import SimpleNamespace
        spec = importlib.util.spec_from_file_location('dev_release_cache', ROOT / 'scripts/dev-release.py')
        self.module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.module)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name).resolve()
        self.caller = self.base / 'caller'
        self.env = {**os.environ, 'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1'}
        self.git('init', '-q', '-b', 'main', self.caller)
        (self.caller / 'file').write_text('committed')
        self.git('-C', self.caller, 'add', '.')
        self.git('-C', self.caller, '-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
                 'commit', '-qm', 'initial')
        self.head = self.git('-C', self.caller, 'rev-parse', 'HEAD')
        self.git('-C', self.caller, 'remote', 'add', 'origin', 'git@github.com:o/r.git')
        self.remote = self.base / 'remote.git'
        self.git('clone', '-q', '--bare', '--no-local', self.caller, self.remote)
        self.state = self.base / 'state'
        self.state.mkdir(mode=0o700)
        self.controller = self.module.Controller(SimpleNamespace(repo='o/r'), self.state)
        self.git('init', '-q', '--bare', self.controller.mirror)
        self.git('--git-dir', self.controller.mirror, 'remote', 'add', 'origin', self.remote)
        patcher = mock.patch.object(self.module, 'ROOT', self.caller)
        patcher.start()
        self.addCleanup(patcher.stop)

    def git(self, *args):
        return subprocess.check_output([GIT, *map(str, args)], env=self.env,
                                       text=True, stderr=subprocess.DEVNULL).strip()

    def seed(self):
        import contextlib
        import io
        output = io.StringIO()
        with contextlib.redirect_stderr(output):
            self.controller.seed_cache()
        self.assertFalse((self.state / 'cache-acquisition').exists())
        self.assertFalse((self.controller.mirror / 'objects/info/alternates').exists())
        return output.getvalue()

    def test_cache_dirty_hooks_config_tags_and_remote_authority(self):
        self.git('-C', self.caller, 'tag', 'v999.0.0')
        (self.caller / 'file').write_text('dirty caller')
        hook = self.caller / '.git/hooks/pre-upload-pack'
        hook.write_text('#!/bin/sh\ntouch "' + str(self.base / 'executed') + '"\nexit 1\n')
        hook.chmod(0o755)
        for name in ('reference-transaction', 'post-checkout', 'post-index-change'):
            executable = hook.parent / name
            executable.write_text(hook.read_text())
            executable.chmod(0o755)
        self.git('-C', self.caller, 'config', 'core.hooksPath', str(hook.parent))
        for key in ('uploadpack.packObjectsHook', 'core.sshCommand'):
            self.git('-C', self.caller, 'config', key, str(hook))
        before = {str(p.relative_to(self.caller)): p.read_bytes()
                  for p in self.caller.rglob('*') if p.is_file()}
        self.assertIn('cache acquired', self.seed())
        self.assertEqual(self.controller.git('rev-parse', 'refs/cache/caller-head'), self.head)
        self.assertEqual(self.controller.git('tag', '--list'), '')
        # Advance remote main without the caller; the authoritative fetch selects it.
        tree = self.git('--git-dir', self.remote, 'rev-parse', self.head + '^{tree}')
        with mock.patch.dict(os.environ, {'GIT_AUTHOR_NAME': 'Test', 'GIT_AUTHOR_EMAIL': 't@example.invalid',
                                        'GIT_COMMITTER_NAME': 'Test', 'GIT_COMMITTER_EMAIL': 't@example.invalid'}):
            remote_head = self.module.run(['git', '--git-dir', self.remote, 'commit-tree', tree,
                                          '-p', self.head, '-m', 'remote advance'], git_env={k: os.environ[k] for k in
                                          ('GIT_AUTHOR_NAME', 'GIT_AUTHOR_EMAIL', 'GIT_COMMITTER_NAME', 'GIT_COMMITTER_EMAIL')})
        self.git('--git-dir', self.remote, 'update-ref', 'refs/heads/main', remote_head)
        self.assertEqual(self.controller.fetch(acquisition=True), remote_head)
        self.assertEqual(self.controller.git('tag', '--list'), '')
        self.assertFalse((self.base / 'executed').exists())
        self.assertEqual(before, {str(p.relative_to(self.caller)): p.read_bytes()
                                 for p in self.caller.rglob('*') if p.is_file()})
        shutil.rmtree(self.caller)
        self.assertEqual(self.controller.git('show', self.head + ':file'), 'committed')

    def test_cache_linked_worktree_and_https_identity(self):
        linked = self.base / 'linked'
        self.git('-C', self.caller, 'worktree', 'add', '--detach', linked, self.head)
        self.git('-C', self.caller, 'config', 'remote.origin.url', 'https://github.com/o/r.git')
        with mock.patch.object(self.module, 'ROOT', linked):
            self.assertIn('cache acquired', self.seed())

    def test_cache_packed_head_and_symlinked_objects(self):
        self.git('-C', self.caller, 'pack-refs', '--all')
        self.assertIn('cache acquired', self.seed())
        objects = self.caller / '.git/objects'
        saved = self.caller / '.git/saved-objects'
        objects.rename(saved)
        objects.symlink_to(saved, target_is_directory=True)
        self.assertIn('cache skipped', self.seed())

    def test_cache_unsupported_foreign_unavailable_symlink_and_alternates(self):
        config = self.caller / '.git/config'
        original = config.read_text()
        cases = ['[remote "origin"]\nurl = https://github.com/foreign/repo.git\n',
                 original + '\n[include]\npath = /nonexistent\n',
                 original + '\n[extensions]\nobjectformat = sha256\n']
        for content in cases:
            config.write_text(content)
            self.assertIn('cache skipped', self.seed())
        config.write_text(original)
        alternate = self.caller / '.git/objects/info/alternates'
        alternate.write_text('/nonexistent\n')
        self.assertIn('cache skipped', self.seed())
        alternate.unlink()
        config.rename(config.with_suffix('.saved'))
        config.symlink_to(config.with_suffix('.saved'))
        self.assertIn('cache skipped', self.seed())
        with mock.patch.object(self.module, 'ROOT', self.base / 'missing'):
            self.assertIn('cache skipped', self.seed())
        config.unlink()
        config.with_suffix('.saved').rename(config)
        config.chmod(0o666)
        self.assertIn('cache skipped', self.seed())
        config.chmod(0o644)
        with mock.patch.object(self.module.os, 'getuid', return_value=os.getuid() + 1):
            self.assertIn('cache skipped', self.seed())

    def test_cache_cannot_replace_failed_acquisition_and_retry_is_bounded(self):
        self.assertIn('cache acquired', self.seed())
        shutil.rmtree(self.remote)
        with mock.patch.object(self.controller, 'git', wraps=self.controller.git) as invoked:
            with self.assertRaisesRegex(self.module.Refusal, 'source_acquisition_failed'):
                self.controller.fetch(acquisition=True)
            self.assertEqual(invoked.call_count, 2)
        self.assertFalse(self.controller.path.exists())
        self.assertEqual(self.controller.git('tag', '--list'), '')

    def test_initial_status_is_read_only_nonblocking_and_lease_based(self):
        missing = self.base / 'missing'
        self.assertEqual(self.module.initial_status(missing)['status'], 'missing_run')
        self.assertFalse(missing.exists())
        with self.module.lease(self.state):
            self.assertEqual(self.module.initial_status(self.state)['status'], 'initializing')
            self.assertFalse(self.controller.path.exists())
        self.assertEqual(self.module.initial_status(self.state)['status'], 'missing_run')
        # No new state, identity or plan is invented by observation.
        self.assertEqual(sorted(p.name for p in self.state.iterdir()), ['lock', 'repository.git'])

    def test_initial_status_refuses_fifo_without_blocking(self):
        os.mkfifo(self.state / 'lock')
        with self.assertRaisesRegex(self.module.Refusal, 'owned regular lock'):
            self.module.initial_status(self.state)

    def test_cache_interruption_cleans_and_never_reaches_remote(self):
        with mock.patch.object(self.module, 'cache_bundle', side_effect=KeyboardInterrupt):
            with self.assertRaises(KeyboardInterrupt):
                self.controller.seed_cache()
        self.assertFalse((self.state / 'cache-acquisition').exists())
        self.assertFalse(self.controller.path.exists())
        scratch = self.state / 'cache-acquisition'
        scratch.mkdir()
        (scratch / 'interrupted').write_text('scratch')
        self.assertIn('cache acquired', self.seed())


class B7JobNameConsumerTests(unittest.TestCase):
    """Verify dev-release.py consumes shadow/cutover validation & separated publication topologies."""

    @classmethod
    def setUpClass(cls):
        import importlib.util
        spec = importlib.util.spec_from_file_location('dev_release_b7', ROOT / 'scripts/dev-release.py')
        cls.mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.mod)

    def test_pr_validation_roster_accepts_legacy_linux_only_check_and_split_base_sharded(self):
        selected = ['functional', 'e2e', 'uix']
        hosted = {
            'container-probes': 'e2e',
            'telemetry-build-smoke': 'perf',
            'telemetry-runtime-smoke': 'perf',
        }
        legacy = {
            'validation / resolve',
            'validation / lint',
            'validation / base (ubuntu-latest)',
            'validation / base (macos-latest)',
            'validation / check (ubuntu-latest)',
            'validation / check (macos-latest)',
            'validation / class functional (ubuntu-latest)',
            'validation / class functional (macos-latest)',
            'validation / class e2e (ubuntu-latest)',
            'validation / class e2e (macos-latest)',
            'validation / class uix (ubuntu-latest)',
            'validation / class uix (macos-latest)',
            'validation / container-probes',
            'validation / telemetry-build-smoke',
            'validation / telemetry-runtime-smoke',
        }
        self.assertTrue(self.mod._matches_release_pr_validation_roster(legacy, selected, hosted))

        # Cutover: macOS aggregator retired, macOS execution jobs remain mandatory.
        linux_only_check = legacy - {'validation / check (macos-latest)'}
        self.assertTrue(self.mod._matches_release_pr_validation_roster(linux_only_check, selected, hosted))

        # Dropping a required macOS execution job or Linux check MUST fail closed.
        self.assertFalse(self.mod._matches_release_pr_validation_roster(
            linux_only_check - {'validation / class functional (macos-latest)'}, selected, hosted))
        self.assertFalse(self.mod._matches_release_pr_validation_roster(
            linux_only_check - {'validation / check (ubuntu-latest)'}, selected, hosted))
        self.assertFalse(self.mod._matches_release_pr_validation_roster(
            linux_only_check | {'validation / foreign'}, selected, hosted))

        # Split-base + sharded cutover topology.
        sharded = {
            'validation / resolve',
            'validation / lint',
            'validation / check (ubuntu-latest)',
            'validation / base-lint-policy (ubuntu-latest)',
            'validation / base-smoke (ubuntu-latest)',
            'validation / base-smoke (macos-latest)',
            'validation / build-test-archive (ubuntu-latest)',
            'validation / build-test-archive (macos-latest)',
            'validation / class functional shard 1/2 (ubuntu-latest)',
            'validation / class functional shard 2/2 (ubuntu-latest)',
            'validation / class functional (macos-latest)',
            'validation / class e2e shard 1/2 (ubuntu-latest)',
            'validation / class e2e shard 2/2 (ubuntu-latest)',
            'validation / class e2e (macos-latest)',
            'validation / class uix (ubuntu-latest)',
            'validation / class uix (macos-latest)',
            'validation / container-probes',
            'validation / telemetry-build-smoke',
            'validation / telemetry-runtime-smoke',
        }
        self.assertTrue(self.mod._matches_release_pr_validation_roster(sharded, selected, hosted))
        # Missing shard 2/2 MUST fail closed.
        self.assertFalse(self.mod._matches_release_pr_validation_roster(
            sharded - {'validation / class functional shard 2/2 (ubuntu-latest)'}, selected, hosted))

    def test_required_verdict_mode_distinguishes_legacy_shadow_and_cutover(self):
        self.assertEqual(self.mod._required_verdict_mode([
            {'name': 'lint', 'bucket': 'pass'},
            {'name': 'check (ubuntu-latest)', 'bucket': 'pass'},
            {'name': 'af task report', 'bucket': 'pass'},
        ]), 'legacy')
        self.assertEqual(self.mod._required_verdict_mode([
            {'name': 'lint', 'bucket': 'pass'},
            {'name': 'ci / gate-verdict', 'bucket': 'pass'},
        ]), 'shadow')
        self.assertEqual(self.mod._required_verdict_mode([
            {'name': 'ci / gate-verdict', 'bucket': 'pass'},
        ]), 'canonical')

    def test_publication_jobs_pass_handles_separated_topology_and_pin_independence(self):
        def run_pub(version, jobs, status='completed'):
            ctrl = object.__new__(self.mod.Controller)
            ctrl.state = {'plan': {'version': version}}
            ctrl.api = lambda endpoint: {'jobs': jobs}
            return ctrl.publication_jobs_pass({'id': 77, 'status': status})

        # Legacy single-job with Pin failure -> passes (Pin is independent).
        self.assertTrue(run_pub('0.16.0-rc.11', [
            {'name': 'sign and publish', 'conclusion': 'success'},
            {'name': 'pin the release in .af/af.lock', 'conclusion': 'failure'},
        ]))

        # Separated B7 RC with skipped qualify-aggregate + failed Pin -> passes!
        self.assertTrue(run_pub('0.16.0-rc.11', [
            {'name': 'resolve the release', 'conclusion': 'success'},
            {'name': 'sign release bundle', 'conclusion': 'success'},
            {'name': 'aggregate exact-payload qualification', 'conclusion': 'skipped'},
            {'name': 'publish', 'conclusion': 'success'},
            {'name': 'pin the release in .af/af.lock', 'conclusion': 'failure'},
        ]))

        # Separated B7 Stable with passing sign + qualify + aggregate + publish + failed Pin -> passes!
        self.assertTrue(run_pub('0.16.0', [
            {'name': 'sign release bundle', 'conclusion': 'success'},
            {'name': 'qualify x86_64-unknown-linux-musl (e2e shard 1)', 'conclusion': 'success'},
            {'name': 'aggregate exact-payload qualification', 'conclusion': 'success'},
            {'name': 'publish', 'conclusion': 'success'},
            {'name': 'pin the release in .af/af.lock', 'conclusion': 'failure'},
        ]))

        # Separated B7 Stable with skipped qualify-aggregate or qualify-exact-payload MUST REFUSE!
        for skipped_name in ('aggregate exact-payload qualification', 'qualify-exact-payload (linux)'):
            with self.assertRaisesRegex(self.mod.Refusal, 'stable release cannot skip exact-payload qualification'):
                run_pub('0.16.0', [
                    {'name': 'sign release bundle', 'conclusion': 'success'},
                    {'name': skipped_name, 'conclusion': 'skipped'},
                    {'name': 'publish', 'conclusion': 'success'},
                ])

        # Separated B7 Stable with failed qualify job MUST REFUSE!
        with self.assertRaisesRegex(self.mod.Refusal, 'release_workflow_failed'):
            run_pub('0.16.0', [
                {'name': 'sign release bundle', 'conclusion': 'success'},
                {'name': 'qualify aarch64-apple-darwin (e2e shard 1)', 'conclusion': 'failure'},
                {'name': 'publish', 'conclusion': 'skipped'},
            ])

        # Separated B7 completed without publish success MUST REFUSE!
        with self.assertRaisesRegex(self.mod.Refusal, 'no successful publication join'):
            run_pub('0.16.0-rc.11', [
                {'name': 'sign release bundle', 'conclusion': 'success'},
                {'name': 'publish', 'conclusion': 'skipped'},
            ])


class ReleaseDriverTimeoutConversion(unittest.TestCase):
    """Regression tests for INC-01: driver-deadline TimeoutExpired converts to exit 124."""

    def setUp(self):
        import importlib.util
        self.tmp = tempfile.TemporaryDirectory(prefix='af-dev-release-timeout-')
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name).resolve()
        spec = importlib.util.spec_from_file_location('dev_release_timeout', ROOT / 'scripts/dev-release.py')
        self.module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.module)

    def _controller(self):
        args = argparse.Namespace(
            command='resume', repo='o/r', remote=str(self.root / 'remote.git'),
            state=self.root / 'state', profile='fast', source=None, version=None,
            format='json', new=False, timeout=5, poll_interval=1, step=True, watch=False,
        )
        ctrl = self.module.Controller(args, self.root / 'state')
        ctrl.state = {
            'schema': self.module.SCHEMA,
            'plan': {
                'repo': 'o/r', 'remote': str(self.root / 'remote.git'),
                'source': 'a' * 40, 'version': '0.16.1-rc.1',
                'branch': 'release/v0.16.1-rc.1',
                'policy': {'schema': 'af.dev-release-policy/3', 'pr_validation': {'workflow': 'ci.yml'}},
                'profile': 'fast', 'executor': 'b' * 64, 'date': '2026-12-29',
                'signing_readiness': 'ok', 'main_policy': 'ok',
            },
            'identity': 'c' * 64,
            'authorization': self.module.AUTHORIZATION,
            'created': 1700000000,
            'updated': 1700000000,
            'candidate': 'd' * 40,
            'candidate_tree': 'e' * 40,
            'receipts': {'checks': {'status': 'waiting', 'at': 1700000000, 'url': 'https://example.test/pr/1'}},
            'stage': 'checks',
            'status': 'waiting',
        }
        return ctrl

    def test_validation_plan_zip_timeout_converts_to_driver_timeout(self):
        ctrl = self._controller()
        selected = {'id': 10, 'run_attempt': 1, 'head_sha': 'd' * 40}
        artifact = {'id': 99, 'name': 'validation-plan-10-1', 'digest': 'sha256:' + '0' * 64}
        clock = iter([100.0, 105.0, 106.0])
        with (mock.patch.object(self.module, 'DRIVER_DEADLINE', 105.0),
              mock.patch.object(self.module.time, 'monotonic', side_effect=lambda: next(clock)),
              mock.patch.object(ctrl, '_resolve_validation_plan_artifact', return_value=(artifact, 1)),
              mock.patch.object(self.module.subprocess, 'run',
                                side_effect=subprocess.TimeoutExpired(['gh', 'api'], 5.0))):
            with self.assertRaises(self.module.DriverTimeout):
                ctrl.validation_plan(selected)

    def test_pr_checks_timeout_converts_to_driver_timeout_and_main_exits_124(self):
        ctrl = self._controller()
        plan = {
            'schema': 'af.test-plan/4', 'profile': 'fast', 'context': 'release_pr',
            'sha': 'f' * 40, 'version': '0.16.1-rc.1', 'labels': [],
            'selected': ['functional'], 'catalog_sha256': '0' * 64, 'classes': {},
        }
        resolver = mock.MagicMock()
        resolver.resolve.return_value = plan
        resolver.catalog.return_value = {'hosted_checks': {}}
        resolver.aggregate.return_value = None
        selected = {
            'id': 10, 'run_attempt': 1, 'head_sha': 'd' * 40,
            'status': 'completed', 'conclusion': 'success',
        }
        jobs = [
            {'id': index, 'name': name, 'status': 'completed', 'conclusion': 'success',
             'head_sha': 'd' * 40, 'run_id': 10, 'run_attempt': 1}
            for index, name in enumerate((
                'validation / resolve', 'validation / lint',
                'validation / base (ubuntu-latest)', 'validation / check (ubuntu-latest)',
                'validation / class functional (ubuntu-latest)',
            ), start=1)
        ]
        clock = iter([200.0, 206.0])
        with (mock.patch.object(self.module, 'DRIVER_DEADLINE', 205.0),
              mock.patch.object(self.module.time, 'monotonic', side_effect=lambda: next(clock)),
              mock.patch.object(ctrl, 'validation_policy', return_value={'id': 1}),
              mock.patch.object(ctrl, 'latest_pr_run', return_value=selected),
              mock.patch.object(ctrl, 'validation_plan',
                                return_value=(plan, {'id': 99, 'name': 'validation-plan-1', 'digest': 'sha256:' + '0' * 64}, resolver, 1)),
              mock.patch.object(ctrl, 'pages', return_value=jobs),
              mock.patch.object(self.module.subprocess, 'run',
                                side_effect=subprocess.TimeoutExpired(['gh', 'pr', 'checks'], 5.0))):
            with self.assertRaises(self.module.DriverTimeout):
                ctrl.pr_checks({'number': 1})

        # Verify main() exits 124 (not 1) and preserves waiting status when DriverTimeout fires.
        state_dir = self.root / 'main-state'
        state_dir.mkdir(mode=0o700)
        run_state = ctrl.state
        run_state['identity'] = self.module.digest(run_state['plan'])
        self.module.save(state_dir / 'run.json', run_state)
        stderr = io.StringIO()
        stdout = io.StringIO()
        argv = ['dev-release.py', 'resume', '--repo', 'o/r', '--remote', str(self.root / 'remote.git'),
                '--state', str(state_dir), '--format', 'json', '--timeout', '5', '--step']
        def fake_plan(self_ctrl, _auth):
            self_ctrl.state = self.module.load(state_dir / 'run.json')

        with (mock.patch.object(sys, 'argv', argv),
              mock.patch.object(self.module, 'check_gh_capabilities', return_value=None),
              mock.patch.object(self.module.Controller, 'plan', fake_plan),
              mock.patch.object(self.module.Controller, 'drive', side_effect=self.module.DriverTimeout),
              mock.patch.object(sys, 'stderr', stderr),
              mock.patch.object(sys, 'stdout', stdout)):
            code = self.module.main()
        self.assertEqual(code, 124, stderr.getvalue())
        saved = self.module.load(state_dir / 'run.json')
        self.assertEqual(saved['status'], 'waiting')
        self.assertNotIn('failure', saved)
        self.assertIn('driver_timeout', saved['receipts']['checks']['next'])

    def test_check_gh_capabilities_distinguishes_driver_timeout_from_probe_timeout(self):
        # Probe timeout BEFORE driver deadline stays Refusal('gh_capability: ...').
        clock_before = iter([10.0, 20.0])
        with (mock.patch.object(self.module, 'DRIVER_DEADLINE', 100.0),
              mock.patch.object(self.module.time, 'monotonic', side_effect=lambda: next(clock_before)),
              mock.patch.object(self.module.subprocess, 'run',
                                side_effect=subprocess.TimeoutExpired(['gh'], 10))):
            with self.assertRaisesRegex(self.module.Refusal, 'gh_capability'):
                self.module.check_gh_capabilities()
        # Timeout AT/AFTER driver deadline converts to DriverTimeout.
        clock_after = iter([98.0, 100.5])
        with (mock.patch.object(self.module, 'DRIVER_DEADLINE', 100.0),
              mock.patch.object(self.module.time, 'monotonic', side_effect=lambda: next(clock_after)),
              mock.patch.object(self.module.subprocess, 'run',
                                side_effect=subprocess.TimeoutExpired(['gh'], 2.0))):
            with self.assertRaises(self.module.DriverTimeout):
                self.module.check_gh_capabilities()

    def test_manifest_command_driver_timeout_exits_124_without_mutating_run_json(self):
        ctrl = self._controller()
        state_dir = self.root / 'manifest-timeout-state'
        state_dir.mkdir(mode=0o700)
        run_state = ctrl.state
        run_state['identity'] = self.module.digest(run_state['plan'])
        self.module.save(state_dir / 'run.json', run_state)
        before = (state_dir / 'run.json').read_bytes()

        argv = ['dev-release.py', 'manifest', '--repo', 'o/r', '--remote', str(self.root / 'remote.git'),
                '--state', str(state_dir), '--format', 'json', '--timeout', '5']
        stderr = io.StringIO()
        stdout = io.StringIO()
        with (mock.patch.object(sys, 'argv', argv),
              mock.patch.object(self.module.Controller, 'blob', side_effect=self.module.DriverTimeout),
              mock.patch.object(sys, 'stderr', stderr),
              mock.patch.object(sys, 'stdout', stdout)):
            code = self.module.main()
        self.assertEqual(code, 124, stderr.getvalue())
        self.assertIn('driver_timeout', stderr.getvalue())
        self.assertIn('manifest interrupted', stderr.getvalue())
        self.assertEqual((state_dir / 'run.json').read_bytes(), before)

        # Also verify raw subprocess.TimeoutExpired inside Controller.blob() converts via run_bounded -> 124.
        stderr2 = io.StringIO()
        clock = iter([500.0, 504.0, 505.5])
        with (mock.patch.object(sys, 'argv', argv),
              mock.patch.object(self.module.time, 'monotonic', side_effect=lambda: next(clock)),
              mock.patch.object(self.module.subprocess, 'run',
                                side_effect=subprocess.TimeoutExpired(['git', 'show'], 1.0)),
              mock.patch.object(sys, 'stderr', stderr2),
              mock.patch.object(sys, 'stdout', io.StringIO())):
            code2 = self.module.main()
        self.assertEqual(code2, 124, stderr2.getvalue())
        self.assertEqual((state_dir / 'run.json').read_bytes(), before)


if __name__ == '__main__':
    unittest.main()
