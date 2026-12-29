# usage: batch.py <taille> <dtype> <lot>
import sys,time,json,os,torch,soundfile as sf,numpy as np
from qwen_tts import Qwen3TTSModel as Q
size,dt,b=sys.argv[1],getattr(torch,sys.argv[2]),int(sys.argv[3])
S0=int(sys.argv[4]) if len(sys.argv)>4 else 0;S1=int(sys.argv[5]) if len(sys.argv)>5 else 99
s=json.load(open("script.json",encoding="utf8"));L=[c for c in s["cues"] if c["type"]=="line"]
refs={x["id"]:next(l for l in L if l["speaker"]==x["id"])["text"] for x in s["speakers"]}
t=time.time();m=Q.from_pretrained("Qwen/Qwen3-TTS-12Hz-"+size+"-Base",device_map="cuda:0",dtype=dt,attn_implementation="sdpa")
P={k:m.create_voice_clone_prompt(ref_audio=f"ref_{k}.wav",ref_text=refs[k]) for k in refs};print("charge",round(time.time()-t),"s",flush=True)
D=f"lot_{size}_{sys.argv[2]}";os.makedirs(D,exist_ok=True);A=T=0
for i in range(S0,min(S1,len(L)),b):
    l=L[i:i+b];torch.manual_seed(20+i);t=time.time()
    w,sr=m.generate_voice_clone(text=[x["text"] for x in l],language=["French"]*len(l),voice_clone_prompt=[P[x["speaker"]][0] for x in l],max_new_tokens=400)
    d=time.time()-t;a=sum(map(len,w))/sr;A+=a;T+=d
    for j,x in enumerate(w):sf.write(f"{D}/{i+j:02}.wav",x,sr)
    print("lot",i,round(a,1),"s audio en",round(d,1),"s",[round(len(x)/sr,1) for x in w],flush=True)
print("TOTAL",size,sys.argv[2],"lot",b,":",round(A,1),"s audio en",round(T,1),"s ; ratio",round(T/A,2),"; pic",round(torch.cuda.max_memory_allocated()/2**30,1),"Go")
