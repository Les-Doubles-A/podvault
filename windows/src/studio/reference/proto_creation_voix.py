# usage: qw.py <0.6B|1.7B> <dtype> <nb repliques>
import sys,time,json,os,torch,soundfile as sf,numpy as np
from qwen_tts import Qwen3TTSModel as Q
DEV="cuda:0" if len(sys.argv)<5 else sys.argv[4]
if DEV=="cpu":torch.set_num_threads(6)
size,dt,n=sys.argv[1],getattr(torch,sys.argv[2]),int(sys.argv[3])
s=json.load(open("script.json",encoding="utf8"));os.makedirs("qwen_"+size,exist_ok=True)
L=[c for c in s["cues"] if c["type"]=="line"]
refs={x["id"]:next(l for l in L if l["speaker"]==x["id"])["text"] for x in s["speakers"]}
def mem():return f"{torch.cuda.max_memory_allocated()/2**30:.1f} Go"
def load(name):
    t=time.time();m=Q.from_pretrained("Qwen/Qwen3-TTS-12Hz-"+name,device_map=DEV,dtype=dt,attn_implementation="sdpa");print(name,"charge en",round(time.time()-t,1),"s",mem(),flush=True);return m
if not all(os.path.exists(f"ref_{k}.wav") for k in refs):
    m=load("1.7B-VoiceDesign")
    for x in s["speakers"]:
        t=time.time();torch.manual_seed(11);w,sr=m.generate_voice_design(text=refs[x["id"]],language="French",instruct=x["voice_description"])
        sf.write(f"ref_{x['id']}.wav",w[0],sr);print("voix creee",x["id"],round(len(w[0])/sr,1),"s audio en",round(time.time()-t,1),"s",mem(),flush=True)
    del m;torch.cuda.empty_cache();torch.cuda.reset_peak_memory_stats()
m=load(size+"-Base");P={k:m.create_voice_clone_prompt(ref_audio=f"ref_{k}.wav",ref_text=refs[k]) for k in refs}
A=T=0
for i,l in enumerate(L[:n]):
    t=time.time();torch.manual_seed(20+i);w,sr=m.generate_voice_clone(text=l["text"],language="French",voice_clone_prompt=P[l["speaker"]])
    d=time.time()-t;a=len(w[0])/sr;A+=a;T+=d;sf.write(f"qwen_{size}/{i:02}.wav",w[0],sr);print(i,round(a,1),"s audio en",round(d,1),"s",flush=True)
print("TOTAL",size,sys.argv[2],round(A,1),"s audio en",round(T,1),"s ; ratio",round(T/A,2),"; pic",mem())
