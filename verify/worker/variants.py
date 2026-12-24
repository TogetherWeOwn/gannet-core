#!/usr/bin/env python3
"""variants.py NAME DIR: puts one deliberate break into the Worker source in DIR (a checkout)."""
import sys
name,d=sys.argv[1:]; A=f'{d}/crates/gateway/src/account.rs'
def sw(a,b):
    s=open(A).read(); assert s.count(a)==1,(a,s.count(a)); open(A,'w').write(s.replace(a,b))
MIS='                return Err(Fail::Http(503, "schema_mismatch"));\n            }\n        }\n        let sql = self.sql();'
def refuse(code):
    sw('        return refused(Refusal::Streams, None, None);',code+'        return refused(Refusal::Streams, None, None);')
    sw('            Err(r) => return refused(Refusal::Policy(r), None, Some(band)),','            Err(r) => {'+code+' return refused(Refusal::Policy(r), None, Some(band)); }')
if name=='good': pass
elif name=='refusal-on-record':  # the refused request stays behind as an ended request
    refuse('''sql.exec("INSERT INTO request (request, fingerprint, model, state, band, surcharge_max, window_at_ms, window_tokens, lease_epoch, lease_expires_ms) VALUES (?1, 'v', 'v', 'released', '1.00', 0, 0, 0, 1, 0)", vec![input.request.as_str().into()])?;''')
elif name=='refusal-takes-credit':  # money leaves the balance, no entry has the request's name
    refuse('''sql.exec("INSERT INTO entry (event_key, fingerprint, kind, monthly_available, monthly_held, wallet_available, wallet_held, recorded_at_ms) VALUES (?1, 'v', 'credit', -1000000, 0, 0, 0, 0)", vec![format!("adj-{}", input.request.as_str()).into()])?;''')
elif name=='accepts-newer-schema':
    sw('if version.first().map(|r| r.v.as_str()) != Some(SCHEMA_VERSION) {','if version.is_empty() {')
elif name=='refusing-build-writes':  # answers 503, and drops a settlement on the way
    sw(MIS,'''                self.sql().exec("DELETE FROM entry WHERE kind = 'settle'", None)?;\n'''+MIS)
elif name=='start-harms-other-accounts':  # an account outside the rollback case loses its settlements when it starts
    sw(MIS,MIS.replace('            }\n        }\n','''            }
            self.sql().exec("DELETE FROM entry WHERE kind = 'settle' AND NOT EXISTS (SELECT 1 FROM entry WHERE event_key IN ('rb-1','idle-settled') OR event_key LIKE '%rb-1%' OR event_key LIKE '%idle-%')", None)?;
        }
'''))
else: sys.exit('no such variant')
