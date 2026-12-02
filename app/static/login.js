const form=document.querySelector('#login');
form.addEventListener('submit',async event=>{
 event.preventDefault();const button=form.querySelector('button'),error=document.querySelector('#error');
 button.disabled=true;error.textContent='';
 try{
  const user=document.querySelector('#username').value,password=document.querySelector('#password').value;
  const bytes=new TextEncoder().encode(user+':'+password);
  const authorization='Basic '+btoa(Array.from(bytes,b=>String.fromCharCode(b)).join(''));
  const response=await fetch('/api/session',{headers:{Authorization:authorization},credentials:'same-origin'});
  if(!response.ok)throw Error(response.status===401?'Username or password was not accepted.':'Desktop sign-in failed. Try again.');
  document.querySelector('#password').value='';location.replace('/embed');
 }catch(problem){error.textContent=problem.message}finally{button.disabled=false}
});
